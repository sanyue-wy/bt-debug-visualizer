//! Simulated-firmware acceptance (task §1.1–§1.4, §3 OI-06/07/08): LIST one item per request,
//! action de-dup by (cmd, seq), `--no-dedup` plan B, persistence / reboot, fault injection,
//! identity and telemetry channels.

use protocol::{
    Frame, FrameKind, ListItem, ParamId, ResultCode, Telemetry, Value, CMD_GET, CMD_HELLO, CMD_LIST,
    CMD_PSET_VERSION, CMD_REPORT_RATE, CMD_SAVE, CMD_SET,
};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};
use transport::{BluetoothTransport, SimConfig, SimParam, SimTransport};

struct Sim {
    transport: SimTransport,
    rx: Receiver<Vec<u8>>,
    deframer: framing::Deframer,
    ready: std::collections::VecDeque<Frame>,
}

impl Sim {
    fn start(cfg: SimConfig) -> Self {
        let mut transport = SimTransport::new(cfg);
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        transport.on_data(Box::new(move |chunk| {
            let _ = tx.send(chunk.to_vec());
            Ok(())
        }));
        transport.connect().unwrap();
        Self {
            transport,
            rx,
            deframer: framing::Deframer::new(),
            ready: std::collections::VecDeque::new(),
        }
    }

    fn send(&mut self, cmd: u8, seq: u8, payload: Vec<u8>) {
        let frame = Frame::request(cmd, seq, payload).unwrap();
        self.transport.write(&framing::encode(&frame.encode()).unwrap()).unwrap();
    }

    fn next_frame(&mut self, timeout: Duration) -> Option<Frame> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(frame) = self.ready.pop_front() {
                return Some(frame);
            }
            let left = deadline.checked_duration_since(Instant::now())?;
            match self.rx.recv_timeout(left) {
                Ok(chunk) => {
                    for raw in self.deframer.push(&chunk).into_iter().flatten() {
                        if let Ok(frame) = Frame::decode(&raw) {
                            self.ready.push_back(frame);
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => return None,
            }
        }
    }

    fn call(&mut self, cmd: u8, seq: u8, payload: Vec<u8>) -> Frame {
        self.send(cmd, seq, payload);
        self.next_frame(Duration::from_secs(2)).expect("response")
    }

    fn await_push(&mut self, cmd: u8, timeout: Duration) -> Option<Frame> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.checked_duration_since(Instant::now())?;
            let frame = self.next_frame(left)?;
            if frame.kind == FrameKind::DevicePush && frame.cmd == cmd {
                return Some(frame);
            }
        }
    }
}

fn params(ids: &[(&str, SimParam)]) -> std::collections::BTreeMap<String, SimParam> {
    ids.iter().map(|(id, p)| ((*id).to_string(), *p)).collect()
}

fn small_config() -> SimConfig {
    let mut cfg = SimConfig::new("test");
    cfg.auto_telemetry = false;
    cfg.params = params(&[
        ("POS_KP", SimParam::float32(2.4)),
        ("POS_KI", SimParam::float32(0.1)),
        ("GYRO_FILT", SimParam::uint8(1.0)),
    ]);
    // Firmware LIST order = parameter-table order, not id sort order.
    cfg.order = vec!["POS_KP".into(), "POS_KI".into(), "GYRO_FILT".into()];
    cfg
}

#[test]
fn list_answers_one_item_per_request() {
    let mut sim = Sim::start(small_config());
    for (index, id, value) in [
        (0u16, "POS_KP", Value::Float32(2.4)),
        (1, "POS_KI", Value::Float32(0.1)),
        (2, "GYRO_FILT", Value::Uint8(1)),
    ] {
        let resp = sim.call(CMD_LIST, 1 + index as u8, protocol::encode_list_request(index));
        assert_eq!(resp.result, Some(ResultCode::Accepted));
        let item = protocol::parse_list_response(&resp.payload).unwrap();
        assert_eq!(item, ListItem { total: 3, index, id: ParamId::new(id).unwrap(), value });
    }
    // index == total → 0x02 with no fields.
    let resp = sim.call(CMD_LIST, 9, protocol::encode_list_request(3));
    assert_eq!(resp.result, Some(ResultCode::UnsupportedParam));
    assert!(resp.payload.is_empty());
}

#[test]
fn ping_reports_state_and_hello_carries_proto_ver() {
    let mut sim = Sim::start(small_config());
    let ping = sim.call(protocol::CMD_PING, 3, vec![]);
    assert_eq!(ping.result, Some(ResultCode::Accepted));
    assert_eq!(protocol::parse_ping_response(&ping.payload).unwrap(), 1);
    let hello = sim.call(CMD_HELLO, 1, vec![]);
    let info = protocol::HelloInfo::decode(&hello).unwrap();
    assert_eq!(info.proto_ver, 0x0100);
    assert_eq!(info.uid, SimConfig::new("x").uid);
}

#[test]
fn save_retry_with_same_seq_is_deduplicated() {
    let mut cfg = small_config();
    cfg.drop_first_response = Some(CMD_SAVE);
    let mut sim = Sim::start(cfg);
    assert_eq!(sim.transport.save_count(), 0);
    // First transmission's response is dropped by the simulated link.
    sim.send(CMD_SAVE, 42, vec![]);
    assert!(sim.next_frame(Duration::from_millis(200)).is_none());
    // The host retries with the same seq (R12) and gets the cached result.
    let retry = sim.call(CMD_SAVE, 42, vec![]);
    assert_eq!(retry.result, Some(ResultCode::Accepted));
    assert_eq!(sim.transport.save_count(), 1, "the action ran once");
}

#[test]
fn no_dedup_reports_0x00ff_and_executes_twice() {
    let mut cfg = small_config();
    cfg.dedup = false;
    cfg.proto_ver = SimConfig::PROTO_NO_DEDUP;
    let mut sim = Sim::start(cfg);
    let hello = sim.call(CMD_HELLO, 1, vec![]);
    assert_eq!(protocol::HelloInfo::decode(&hello).unwrap().proto_ver, 0x00FF);
    sim.call(CMD_SAVE, 7, vec![]);
    sim.call(CMD_SAVE, 7, vec![]);
    assert_eq!(sim.transport.save_count(), 2, "plan B: the firmware cannot de-duplicate");
}

#[test]
fn persist_and_reboot_restore_only_saved_values() {
    let dir = tempfile::tempdir().unwrap();
    let flash = dir.path().join("flash.json");
    let mut cfg = small_config();
    cfg.persist = Some(flash.clone());
    cfg.pset_ver = 4;
    let mut sim = Sim::start(cfg);
    // Change one value in RAM, save, then change another without saving.
    sim.call(CMD_SET, 1, protocol::encode_set(&ParamId::new("POS_KP").unwrap(), Value::Float32(3.5)));
    sim.call(CMD_SET, 2, protocol::encode_set(&ParamId::new("POS_KI").unwrap(), Value::Float32(0.9)));
    sim.call(CMD_SAVE, 3, vec![]);
    // The parameter-set version is persisted by 0x21, not by the config default.
    sim.call(CMD_PSET_VERSION, 4, protocol::encode_pset_version(5));
    // RAM-only change after SAVE (never written to flash).
    sim.call(CMD_SET, 5, protocol::encode_set(&ParamId::new("GYRO_FILT").unwrap(), Value::Uint8(5)));
    sim.transport.disconnect();
    drop(sim);

    // Power-on from flash: saved values survive, the unsaved RAM change returns to default.
    let mut cfg = small_config();
    cfg.persist = Some(flash);
    cfg.reboot = true;
    let mut sim = Sim::start(cfg);
    let get = sim.call(CMD_GET, 1, protocol::encode_get(&ParamId::new("POS_KP").unwrap()));
    let (_, value) = protocol::parse_get_response(&get.payload).unwrap();
    assert_eq!(value.as_f64(), 3.5);
    let get = sim.call(CMD_GET, 2, protocol::encode_get(&ParamId::new("POS_KI").unwrap()));
    let (_, value) = protocol::parse_get_response(&get.payload).unwrap();
    assert!((value.as_f64() - 0.9).abs() < 1e-6, "saved before the power cycle");
    let get = sim.call(CMD_GET, 4, protocol::encode_get(&ParamId::new("GYRO_FILT").unwrap()));
    let (_, value) = protocol::parse_get_response(&get.payload).unwrap();
    assert_eq!(value.as_f64(), 1.0, "RAM-only change lost on power cycle");
    let hello = sim.call(CMD_HELLO, 3, vec![]);
    assert_eq!(
        protocol::HelloInfo::decode(&hello).unwrap().pset_ver,
        5,
        "0x21 value survives the power cycle"
    );
}

#[test]
fn reject_param_and_reject_nth_return_the_requested_code() {
    let mut cfg = small_config();
    cfg.params = (1..=12)
        .map(|i| (format!("P{i}"), SimParam::float32(i as f64)))
        .collect();
    cfg.reject = vec![("P3".to_string(), 1)];
    cfg.reject_nth = Some((4, 2));
    let mut sim = Sim::start(cfg);
    let set = |sim: &mut Sim, seq: u8, id: &str| {
        sim.call(CMD_SET, seq, protocol::encode_set(&ParamId::new(id).unwrap(), Value::Float32(1.0)))
            .result
            .unwrap()
    };
    assert_eq!(set(&mut sim, 1, "P1"), ResultCode::Accepted);
    // `--reject P3:1` rejects every SET on that parameter with code 0x01.
    assert_eq!(set(&mut sim, 2, "P3"), ResultCode::OutOfRange);
    assert_eq!(set(&mut sim, 3, "P4"), ResultCode::Accepted);
    // The 4th executed SET (P3 counted) is rejected by `--reject-nth 4:2`.
    assert_eq!(set(&mut sim, 4, "P5"), ResultCode::UnsupportedParam);
}

#[test]
fn configured_identity_is_reported_in_hello() {
    let mut cfg = small_config();
    cfg.uid = [0xAA; 12];
    cfg.name = "car-A".into();
    let mut sim = Sim::start(cfg);
    let hello = sim.call(CMD_HELLO, 1, vec![]);
    assert_eq!(protocol::uid_hex(&protocol::HelloInfo::decode(&hello).unwrap().uid), "AAAAAAAAAAAAAAAAAAAAAAAA");
}

#[test]
fn set_rate_drives_the_telemetry_channel_cadence() {
    let mut cfg = small_config();
    cfg.auto_telemetry = true;
    cfg.rate_hz = 100;
    cfg.telemetry_channels = vec![1, 2, 9];
    let mut sim = Sim::start(cfg);
    let started = Instant::now();
    let mut counts = std::collections::BTreeMap::<u8, u32>::new();
    while started.elapsed() < Duration::from_secs(10) {
        let Some(frame) = sim.await_push(protocol::CMD_TELEMETRY, Duration::from_secs(2)) else { break };
        let tel = Telemetry::decode(&frame.payload).unwrap();
        *counts.entry(tel.ch).or_default() += 1;
    }
    for ch in [1u8, 2, 9] {
        let n = *counts.get(&ch).unwrap_or(&0);
        // 10 s ±2 % of 100 Hz.
        assert!((980..=1020).contains(&n), "ch{ch}: {n} frames in 10 s");
    }
    // Channel 1 is the five-value motor frame (appendix A v1.2 §5.4.1).
    let mut cfg = small_config();
    cfg.auto_telemetry = true;
    cfg.telemetry_channels = vec![1];
    let mut sim = Sim::start(cfg);
    let frame = sim.await_push(protocol::CMD_TELEMETRY, Duration::from_secs(2)).unwrap();
    let tel = Telemetry::decode(&frame.payload).unwrap();
    assert_eq!(tel.values.len(), 5);
}

#[test]
fn report_hz_parameter_moves_the_same_rate_variable() {
    let mut cfg = small_config();
    cfg.params.insert("REPORT_HZ".into(), SimParam::uint8(50.0));
    let mut sim = Sim::start(cfg);
    let set = sim.call(
        CMD_SET,
        1,
        protocol::encode_set(&ParamId::new("REPORT_HZ").unwrap(), Value::Uint8(20)),
    );
    assert_eq!(set.result, Some(ResultCode::Accepted));
    let echo = sim.call(CMD_REPORT_RATE, 2, protocol::encode_report_rate(20));
    assert_eq!(echo.result, Some(ResultCode::Accepted));
    let ver = sim.call(CMD_PSET_VERSION, 3, protocol::encode_pset_version(2));
    assert_eq!(ver.result, Some(ResultCode::Accepted));
}

// ---------------------------------------------------------------------------
// v1.3 动作链路仿真固件（T3）：解析 `0x32` 阶跃 → 推送 `0x11` 一阶滞后遥测，
// `0x31` 幂等立即停止。用于验证 autotune 链路层（请求/响应字节、遥测字段顺序、停止语义）。
// 与上面基于 `SimTransport` 的 v1.2 用例并列，互不干扰。
// ---------------------------------------------------------------------------
mod motion_link_sim {
    use protocol::{
        encode_estop, encode_motor_ctrl, encode_motor_ctrl_response, parse_motor_ctrl,
        parse_motor_ctrl_response, Frame, FrameKind, MotorCtrl, MotorCtrlAck, ResultCode, Telemetry,
        CMD_ESTOP, CMD_MOTOR_CTRL, CMD_TELEMETRY, TELEM_CH_MOTOR,
    };
    use std::collections::VecDeque;

    /// 确定性一阶滞后 + 纯滞后 + 固定种子噪声的仿真电机固件。
    struct LagFirmware {
        motor_id: u8,
        gain: f32,
        alpha: f32,
        dead_steps: usize,
        line: VecDeque<f32>,
        y: f32,
        u: f32,
        mode: u8,
        t_ms: u32,
        dt_ms: u32,
        estopped: bool,
        noise: u32,
        encoder: u32,
    }

    impl LagFirmware {
        fn new(motor_id: u8, gain: f32, tau_ms: f32, dead_steps: usize, dt_ms: u32) -> Self {
            Self {
                motor_id,
                gain,
                alpha: (-(dt_ms as f32) / tau_ms).exp(),
                dead_steps,
                line: VecDeque::new(),
                y: 0.0,
                u: 0.0,
                mode: 0,
                t_ms: 0,
                dt_ms,
                estopped: false,
                noise: 0x1234_5678,
                encoder: 0,
            }
        }

        /// 处理一帧主机请求，返回响应帧的线缆字节（COBS）。
        fn on_request(&mut self, frame: &Frame) -> Vec<u8> {
            let resp = match frame.cmd {
                CMD_MOTOR_CTRL => match parse_motor_ctrl(&frame.payload) {
                    Ok(req) => {
                        self.motor_id = req.motor_id;
                        self.mode = req.mode;
                        self.u = if req.mode == 0 { 0.0 } else { req.target };
                        let ack = MotorCtrlAck { motor_id: req.motor_id, mode: req.mode };
                        Frame::response(
                            CMD_MOTOR_CTRL,
                            frame.seq,
                            ResultCode::Accepted,
                            encode_motor_ctrl_response(ack),
                        )
                    }
                    Err(_) => Frame::response(CMD_MOTOR_CTRL, frame.seq, ResultCode::FrameFormat, Vec::new()),
                },
                CMD_ESTOP => {
                    // 0x31 幂等安全指令：立即停止运动、解除输出。
                    self.estopped = true;
                    self.mode = 0;
                    self.u = 0.0;
                    Frame::response(CMD_ESTOP, frame.seq, ResultCode::Accepted, encode_estop())
                }
                other => Frame::response(other, frame.seq, ResultCode::UnknownCommand, Vec::new()),
            };
            match resp {
                Ok(f) => framing::encode(&f.encode()).unwrap_or_default(),
                Err(_) => Vec::new(),
            }
        }

        /// 推进一个控制周期；`Some(wire)` 为一帧 `0x11` 推送，`None` 表示空闲/已急停。
        /// `0x31` 之后本函数永远返回 `None`（不再产生运动样本）。
        fn tick(&mut self) -> Option<Vec<u8>> {
            if self.estopped || self.mode == 0 {
                return None;
            }
            self.t_ms = self.t_ms.wrapping_add(self.dt_ms);
            self.line.push_back(self.u);
            let u_d = if self.line.len() > self.dead_steps {
                self.line.pop_front().unwrap_or(0.0)
            } else {
                0.0
            };
            let target = self.gain * u_d;
            self.y = self.alpha * self.y + (1.0 - self.alpha) * target;
            self.noise = self.noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let unit = ((self.noise >> 8) as f32) / (1u32 << 24) as f32;
            let measured = self.y + (unit - 0.5) * 2.0 * 0.1;
            self.encoder = (self.encoder + (measured.abs() * 16.0) as u32) & 0x00FF_FFFF;
            // 字段顺序遵从附录 A §4：`[motor_id, target, measured, output_pct, encoder_count]`。
            let values = vec![self.motor_id as f32, self.u, measured, 50.0, self.encoder as f32];
            let payload = Telemetry { ch: TELEM_CH_MOTOR, ts_ms: self.t_ms, values }.encode().ok()?;
            let frame = Frame::device(CMD_TELEMETRY, payload).ok()?;
            framing::encode(&frame.encode()).ok()
        }
    }

    /// 主机侧：把请求编码成线缆字节喂给固件，并把响应/推送解码回 `Frame`。
    struct Host {
        fw_def: framing::Deframer,
        host_def: framing::Deframer,
        seq: u8,
    }

    impl Host {
        fn new() -> Self {
            Self { fw_def: framing::Deframer::new(), host_def: framing::Deframer::new(), seq: 1 }
        }

        fn request(&mut self, fw: &mut LagFirmware, cmd: u8, payload: Vec<u8>) -> Frame {
            let req = Frame::request(cmd, self.seq, payload).expect("合法主机请求");
            self.seq = self.seq.wrapping_add(1).max(1);
            let wire = framing::encode(&req.encode()).expect("COBS 编码");
            let inbound: Vec<Frame> = self
                .fw_def
                .push(&wire)
                .into_iter()
                .map(|raw| Frame::decode(&raw.expect("固件侧解帧")).expect("解码请求"))
                .collect();
            let frame = inbound.into_iter().next().expect("至少一帧请求");
            let out = fw.on_request(&frame);
            self.host_def
                .push(&out)
                .into_iter()
                .map(|raw| Frame::decode(&raw.expect("主机侧解帧")).expect("解码响应"))
                .next()
                .expect("固件返回响应")
        }

        fn tick(&mut self, fw: &mut LagFirmware) -> Option<Frame> {
            let wire = fw.tick()?;
            self.host_def
                .push(&wire)
                .into_iter()
                .map(|raw| Frame::decode(&raw.expect("主机侧解帧")).expect("解码遥测"))
                .next()
        }
    }

    fn motor_step(payload_target: f32) -> Vec<u8> {
        encode_motor_ctrl(MotorCtrl { motor_id: 0, mode: 1, target: payload_target, timeout_ms: 1000 })
    }

    #[test]
    fn motor_ctrl_round_trip_and_telemetry_field_order() {
        let mut fw = LagFirmware::new(0, 1.0, 200.0, 3, 50);
        let mut host = Host::new();

        let resp = host.request(&mut fw, CMD_MOTOR_CTRL, motor_step(100.0));
        assert!(resp.is_response());
        assert_eq!(resp.cmd, CMD_MOTOR_CTRL);
        assert_eq!(resp.result, Some(ResultCode::Accepted));
        let ack = parse_motor_ctrl_response(&resp.payload).expect("0x32 响应载荷");
        assert_eq!(ack, MotorCtrlAck { motor_id: 0, mode: 1 });

        let mut measureds = Vec::new();
        for _ in 0..30 {
            let t = host.tick(&mut fw).expect("运动中应有 0x11 推送");
            assert_eq!(t.cmd, CMD_TELEMETRY);
            assert_eq!(t.kind, FrameKind::DevicePush);
            let telem = Telemetry::decode(&t.payload).expect("遥测载荷");
            assert_eq!(telem.ch, TELEM_CH_MOTOR);
            assert_eq!(telem.values.len(), 5);
            assert_eq!(telem.values[0], 0.0, "values[0] = motor_id");
            assert_eq!(telem.values[1], 100.0, "values[1] = target");
            assert_eq!(telem.values[3], 50.0, "values[3] = output_pct");
            measureds.push(telem.values[2]);
        }
        assert!(measureds[0].abs() < 1.0, "起始应当接近零，实得 {}", measureds[0]);
        assert!(measureds.last().unwrap() > &99.0, "末值应接近目标，实得 {:?}", measureds.last());
    }

    #[test]
    fn estop_stops_motion_samples() {
        let mut fw = LagFirmware::new(0, 1.0, 200.0, 3, 50);
        let mut host = Host::new();
        let _ = host.request(&mut fw, CMD_MOTOR_CTRL, motor_step(100.0));
        assert!(host.tick(&mut fw).is_some(), "急停前应产生运动样本");

        let stop = host.request(&mut fw, CMD_ESTOP, encode_estop());
        assert!(stop.is_response());
        assert_eq!(stop.result, Some(ResultCode::Accepted));

        assert!(host.tick(&mut fw).is_none(), "0x31 之后不得再产生运动样本");
        assert!(host.tick(&mut fw).is_none());
    }

    #[test]
    fn telemetry_layout_matches_appendix_a() {
        // 金样 `telem_ch11_motor1` 的 L2 载荷（docs/v13_golden_frames.json）。
        let telem = Telemetry {
            ch: TELEM_CH_MOTOR,
            ts_ms: 1000,
            values: vec![0.0, 100.0, 99.0, 12.5, 40.0],
        };
        let expected: Vec<u8> = vec![
            0x11, 0x00, 0x00, 0x03, 0xe8, 0x05, // ch | ts_ms | cnt
            0x00, 0x00, 0x00, 0x00, // motor_id 0.0
            0x42, 0xc8, 0x00, 0x00, // target 100.0
            0x42, 0xc6, 0x00, 0x00, // measured 99.0
            0x41, 0x48, 0x00, 0x00, // output_pct 12.5
            0x42, 0x20, 0x00, 0x00, // encoder_count 40.0
        ];
        assert_eq!(telem.encode().unwrap(), expected);
    }
}
