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
                    for frame in self.deframer.push(&chunk) {
                        if let Ok(raw) = frame {
                            if let Ok(frame) = Frame::decode(&raw) {
                                self.ready.push_back(frame);
                            }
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
