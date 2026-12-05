//! Transport layer (R4, R23, V21): one byte-stream interface for SPP, BLE and mocks.
//!
//! `serialport` is confined to a dedicated OS thread. That thread owns the port, does the
//! blocking reads with a short timeout, and drains a write queue; tokio never blocks on it.
//! Data and state are pushed out through callbacks, which upper layers wire into channels.
//!
//! The BLE transport (transparent modules such as DX-BT24) lives in [`ble`]. It presents the
//! same byte-stream contract: GATT notifications are fed to `on_data` unchanged, and frames
//! written by the upper layer are split at MTU size. Frame boundaries are not preserved, which
//! is exactly what the L1 deframer upstream expects.
//!
//! The mock transport replays a captured byte stream from a file (R4 "模拟型号") so the whole
//! pipeline can be exercised without hardware (AC-04, AC-31).

mod ble;
pub use ble::{
    BleConfig, BleDeviceInfo, BleTransport, BT24_NOTIFY, BT24_SERVICE, BT24_WRITE, BT24_WRITE_ONLY,
    is_mac, list_ble_devices, sig_uuid,
};

use errors::{
    ErrorDef, CONNECT_TIMEOUT, NOT_CONNECTED, PORT_LOST, PORT_OPEN_FAILED, PORT_WRITE_FAILED,
    lookup,
};
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// R23: serial defaults, pending confirmation as T2. 115200 / 8 / 1 / None / no flow control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SerialParams {
    pub baud: u32,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
}

impl Default for SerialParams {
    fn default() -> Self {
        Self {
            baud: 115_200,
            connect_timeout: Duration::from_secs(5),
            read_timeout: Duration::from_millis(50),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortInfo {
    pub port_name: String,
    pub kind: String, // "bluetooth" | "usb" | "pci" | "unknown"
    pub product: Option<String>,
}

/// List COM ports without opening them. Bluetooth SPP ports are marked so the UI can sort them.
pub fn list_ports() -> Result<Vec<PortInfo>, TransportError> {
    let ports = serialport::available_ports().map_err(|e| TransportError::OpenFailed(e.to_string()))?;
    Ok(ports
        .into_iter()
        .map(|p| {
            let (kind, product) = match p.port_type {
                serialport::SerialPortType::BluetoothPort => ("bluetooth".to_string(), None),
                serialport::SerialPortType::UsbPort(u) => ("usb".to_string(), u.product),
                serialport::SerialPortType::PciPort => ("pci".to_string(), None),
                _ => ("unknown".to_string(), None),
            };
            PortInfo { port_name: p.port_name, kind, product }
        })
        .collect())
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum TransportError {
    #[error("5004 serial port open failed: {0}")]
    OpenFailed(String),
    /// BLE shares the 5004 code but must not talk about serial ports in the message.
    #[error("5004 BLE link open failed: {0}")]
    BleOpenFailed(String),
    #[error("5008 serial port write failed: {0}")]
    WriteFailed(String),
    #[error("5009 not connected")]
    NotConnected,
    #[error("5010 connect timeout")]
    ConnectTimeout,
    #[error("5005 port lost: {0}")]
    PortLost(String),
    #[error("transport configuration error: {0}")]
    Config(String),
    #[error("transport already connected")]
    AlreadyConnected,
}

impl TransportError {
    pub fn code(&self) -> u16 {
        match self {
            TransportError::OpenFailed(_) | TransportError::BleOpenFailed(_) => PORT_OPEN_FAILED,
            TransportError::WriteFailed(_) => PORT_WRITE_FAILED,
            TransportError::NotConnected => NOT_CONNECTED,
            TransportError::ConnectTimeout => CONNECT_TIMEOUT,
            TransportError::PortLost(_) => PORT_LOST,
            TransportError::Config(_) => PORT_OPEN_FAILED,
            TransportError::AlreadyConnected => NOT_CONNECTED,
        }
    }

    pub fn info(&self) -> &'static ErrorDef {
        lookup(self.code()).expect("transport codes are in ERROR_TABLE")
    }

    /// Operator-facing wording for the audit log and the UI. Code 5004 is shared with SPP,
    /// so a BLE failure must not tell the operator to check a serial port.
    pub fn hint(&self) -> (&'static str, &'static str) {
        match self {
            TransportError::BleOpenFailed(_) => (
                "BLE 链路打开失败",
                "确认模组上电、未被其他主机连接、名称/MAC 正确；UUID 不同时用 --ble-notify/--ble-write 覆盖",
            ),
            _ => {
                let info = self.info();
                (info.meaning, info.action)
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum TransportEvent {
    Connected,
    Disconnected,
    Error(TransportError),
}

/// Adapter interface (requirements §3.6, extension principle 6). Adding BLE must only add an
/// implementation; no business-layer code changes.
pub trait BluetoothTransport: Send {
    fn connect(&mut self) -> Result<(), TransportError>;
    fn disconnect(&mut self);
    fn is_connected(&self) -> bool;
    fn write(&mut self, bytes: &[u8]) -> Result<(), TransportError>;
    /// Highest-priority write path for the `0x31` estop frame: it must not wait behind queued
    /// (motion) frames. The default is a plain [`BluetoothTransport::write`]; SPP and BLE
    /// override it with a dedicated channel that jumps the queue and drops pending frames.
    fn send_estop(&mut self, bytes: &[u8]) -> Result<(), TransportError> {
        self.write(bytes)
    }
    /// Called from the transport's own I/O thread with raw byte chunks (may split frames).
    fn on_data(&mut self, cb: DataCb);
    fn on_state(&mut self, cb: StateCb);
    fn name(&self) -> &str;
}

/// Raw inbound byte chunks (may split frames) handed to the pipeline. Returning an error stops
/// the link so the stream framer cannot continue after a dropped chunk.
pub type DataCb = Box<dyn FnMut(&[u8]) -> Result<(), TransportError> + Send>;
/// Connection/lifecycle events handed to the pipeline.
pub type StateCb = Box<dyn FnMut(TransportEvent) + Send>;

const WRITE_QUEUE_CAPACITY: usize = 32;
const ESTOP_QUEUE_CAPACITY: usize = 8;
const MAX_WRITE_SIZE: usize = 64 * 1024;

fn validate_write_size(bytes: &[u8]) -> Result<(), TransportError> {
    if bytes.len() > MAX_WRITE_SIZE {
        return Err(TransportError::WriteFailed("one transport write may contain at most 64 KiB".into()));
    }
    Ok(())
}

fn try_queue_write(tx: &SyncSender<Vec<u8>>, bytes: &[u8]) -> Result<(), TransportError> {
    validate_write_size(bytes)?;
    tx.try_send(bytes.to_vec()).map_err(|error| match error {
        mpsc::TrySendError::Full(_) => TransportError::WriteFailed("transport write queue is full".into()),
        mpsc::TrySendError::Disconnected(_) => TransportError::PortLost("transport writer stopped".into()),
    })
}

fn take_spp_estop_and_clear_pending(
    estop_rx: &mpsc::Receiver<Vec<u8>>,
    write_rx: &mpsc::Receiver<Vec<u8>>,
) -> Option<Vec<u8>> {
    let frame = estop_rx.try_recv().ok()?;
    while write_rx.try_recv().is_ok() {}
    Some(frame)
}

// ---------------------------------------------------------------------------
// SPP
// ---------------------------------------------------------------------------

/// Classic Bluetooth SPP through a virtual COM port.
///
/// Opening a Windows SPP "outgoing" COM port may block for seconds while the RFCOMM channel is
/// established (R23), so the open happens on the I/O thread and `connect` waits with a timeout.
pub struct SppTransport {
    port_name: String,
    params: SerialParams,
    connected: bool,
    stop: Arc<AtomicBool>,
    write_tx: Option<SyncSender<Vec<u8>>>,
    /// Highest-priority channel drained ahead of `write_tx` by the writer thread.
    estop_tx: Option<SyncSender<Vec<u8>>>,
    join: Option<JoinHandle<()>>,
    on_data: Option<DataCb>,
    on_state: Option<StateCb>,
}

impl SppTransport {
    pub fn new(port_name: impl Into<String>, params: SerialParams) -> Self {
        Self {
            port_name: port_name.into(),
            params,
            connected: false,
            stop: Arc::new(AtomicBool::new(false)),
            write_tx: None,
            estop_tx: None,
            join: None,
            on_data: None,
            on_state: None,
        }
    }

}

impl BluetoothTransport for SppTransport {
    fn connect(&mut self) -> Result<(), TransportError> {
        if self.connected {
            return Err(TransportError::AlreadyConnected);
        }
        let mut on_data = self.on_data.take().ok_or_else(|| TransportError::Config("data callback not set".into()))?;
        let on_state = self.on_state.take().ok_or_else(|| TransportError::Config("state callback not set".into()))?;
        let stop = self.stop.clone();
        stop.store(false, Ordering::SeqCst);
        let (write_tx, write_rx) = mpsc::sync_channel::<Vec<u8>>(WRITE_QUEUE_CAPACITY);
        let (estop_tx, estop_rx) = mpsc::sync_channel::<Vec<u8>>(ESTOP_QUEUE_CAPACITY);
        let (open_tx, open_rx) = mpsc::channel::<Result<(), TransportError>>();
        self.write_tx = Some(write_tx);
        self.estop_tx = Some(estop_tx);

        let port_name = self.port_name.clone();
        let params = self.params;
        // Reader and writer both emit state events, so the callback is shared.
        let on_state = Arc::new(Mutex::new(on_state));
        let thread_name = format!("spp-io-{port_name}");
        let join = thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                let port = serialport::new(&port_name, params.baud)
                    .data_bits(serialport::DataBits::Eight)
                    .parity(serialport::Parity::None)
                    .stop_bits(serialport::StopBits::One)
                    .flow_control(serialport::FlowControl::None)
                    .timeout(params.read_timeout)
                    .open();
                let mut read_port = match port {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = open_tx.send(Err(TransportError::OpenFailed(e.to_string())));
                        emit(&on_state, TransportEvent::Error(TransportError::OpenFailed(e.to_string())));
                        return;
                    }
                };
                if stop.load(Ordering::SeqCst) {
                    let _ = open_tx.send(Err(TransportError::ConnectTimeout));
                    return;
                }
                // Clone the handle for a dedicated writer thread so writes never wait behind
                // the 50 ms read timeout.
                let write_port = match read_port.try_clone() {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = open_tx.send(Err(TransportError::OpenFailed(e.to_string())));
                        emit(&on_state, TransportEvent::Error(TransportError::OpenFailed(e.to_string())));
                        return;
                    }
                };
                let writer = thread::Builder::new()
                    .name(format!("spp-wr-{port_name}"))
                    .spawn({
                        let stop = stop.clone();
                        let on_state = on_state.clone();
                        move || spp_writer_loop(write_port, write_rx, estop_rx, stop, on_state)
                    })
                    .ok();
                let _ = open_tx.send(Ok(()));
                emit(&on_state, TransportEvent::Connected);
                let mut buf = [0u8; 1024];
                loop {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    match read_port.read(&mut buf) {
                        Ok(0) => {}
                        Ok(n) => {
                            if let Err(e) = on_data(&buf[..n]) {
                                stop.store(true, Ordering::SeqCst);
                                emit(&on_state, TransportEvent::Error(e));
                                break;
                            }
                        }
                        Err(e) if is_timeout(&e) => {}
                        Err(e) => {
                            emit(&on_state, TransportEvent::Error(TransportError::PortLost(e.to_string())));
                            break;
                        }
                    }
                }
                stop.store(true, Ordering::SeqCst);
                if let Some(w) = writer {
                    let _ = w.join();
                }
                emit(&on_state, TransportEvent::Disconnected);
            })
            .map_err(|e| TransportError::OpenFailed(format!("spawn I/O thread: {e}")))?;
        self.join = Some(join);

        match open_rx.recv_timeout(self.params.connect_timeout) {
            Ok(Ok(())) => {
                self.connected = true;
                Ok(())
            }
            Ok(Err(e)) => {
                self.stop.store(true, Ordering::SeqCst);
                Err(e)
            }
            Err(_) => {
                // Preserve the callback contract for a later successful open: the thread still
                // owns them, so this transport cannot be reused. Report timeout per R15.
                self.stop.store(true, Ordering::SeqCst);
                Err(TransportError::ConnectTimeout)
            }
        }
    }

    fn disconnect(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.write_tx = None;
        self.estop_tx = None;
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        self.connected = false;
    }

    fn is_connected(&self) -> bool {
        self.connected && !self.stop.load(Ordering::SeqCst)
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), TransportError> {
        if !self.is_connected() {
            return Err(TransportError::NotConnected);
        }
        let tx = self.write_tx.as_ref().ok_or(TransportError::NotConnected)?;
        try_queue_write(tx, bytes)
    }

    fn send_estop(&mut self, bytes: &[u8]) -> Result<(), TransportError> {
        if !self.is_connected() {
            return Err(TransportError::NotConnected);
        }
        let tx = self.estop_tx.as_ref().ok_or(TransportError::NotConnected)?;
        try_queue_write(tx, bytes)
    }

    fn on_data(&mut self, cb: DataCb) {
        self.on_data = Some(cb);
    }

    fn on_state(&mut self, cb: StateCb) {
        self.on_state = Some(cb);
    }

    fn name(&self) -> &str {
        &self.port_name
    }
}

impl Drop for SppTransport {
    fn drop(&mut self) {
        self.disconnect();
    }
}

/// Emit one state event through the shared callback.
fn emit(on_state: &Arc<Mutex<StateCb>>, ev: TransportEvent) {
    if let Ok(mut cb) = on_state.lock() {
        cb(ev);
    }
}

/// Dedicated SPP writer thread: estop frames jump the queue and are flushed at once, while the
/// normal queue is drained with a short wait so shutdown stays responsive. Writing here never
/// blocks the reader thread.
fn spp_writer_loop(
    mut port: Box<dyn serialport::SerialPort>,
    write_rx: mpsc::Receiver<Vec<u8>>,
    estop_rx: mpsc::Receiver<Vec<u8>>,
    stop: Arc<AtomicBool>,
    on_state: Arc<Mutex<StateCb>>,
) {
    while !stop.load(Ordering::SeqCst) {
        // Highest priority: the estop reaches the wire ahead of any queued frame.
        if let Some(frame) = take_spp_estop_and_clear_pending(&estop_rx, &write_rx) {
            if let Err(e) = port.write_all(&frame) {
                emit(&on_state, TransportEvent::Error(TransportError::WriteFailed(e.to_string())));
                stop.store(true, Ordering::SeqCst);
                break;
            }
            if let Err(e) = port.flush() {
                emit(&on_state, TransportEvent::Error(TransportError::WriteFailed(e.to_string())));
                stop.store(true, Ordering::SeqCst);
                break;
            }
            continue;
        }
        match write_rx.recv_timeout(Duration::from_millis(5)) {
            Ok(chunk) => {
                if let Err(e) = port.write_all(&chunk) {
                    emit(&on_state, TransportEvent::Error(TransportError::WriteFailed(e.to_string())));
                    stop.store(true, Ordering::SeqCst);
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn is_timeout(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock)
}

// ---------------------------------------------------------------------------
// Mock (simulated model adapter)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct MockConfig {
    pub file: PathBuf,
    /// Maximum bytes per callback chunk, capped at 8 KiB; 1 reproduces byte-by-byte splits.
    pub chunk_size: usize,
    /// Delay between chunks, so a mock device behaves like a stream, not a burst.
    pub chunk_delay: Duration,
}

const MOCK_READ_BUFFER_SIZE: usize = 8 * 1024;
const MOCK_WRITE_CAPACITY: usize = 2048;
const MOCK_WRITE_BYTE_CAPACITY: usize = 128 * 1024;

impl MockConfig {
    pub fn new(file: impl Into<PathBuf>) -> Self {
        Self { file: file.into(), chunk_size: 7, chunk_delay: Duration::from_millis(2) }
    }
}

#[derive(Default)]
struct MockWriteHistory {
    entries: VecDeque<Vec<u8>>,
    bytes: usize,
    dropped: u64,
}

/// Replays a recorded byte stream and retains recent writes for inspection.
pub struct MockTransport {
    config: MockConfig,
    connected: bool,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    writes: Mutex<MockWriteHistory>,
    on_data: Option<DataCb>,
    on_state: Option<StateCb>,
    name: String,
}

impl MockTransport {
    pub fn new(config: MockConfig) -> Self {
        let name = format!("mock:{}", config.file.display());
        Self {
            config,
            connected: false,
            stop: Arc::new(AtomicBool::new(false)),
            join: None,
            writes: Mutex::new(MockWriteHistory::default()),
            on_data: None,
            on_state: None,
            name,
        }
    }

    /// Recent complete writes, oldest first, limited to 2048 entries and 128 KiB in total.
    /// Writes exceeding 128 KiB are accepted but omitted from this diagnostic history.
    pub fn writes(&self) -> Vec<Vec<u8>> {
        self.writes.lock().unwrap().entries.iter().cloned().collect()
    }

    /// Number of writes evicted or omitted from diagnostic history since construction.
    pub fn dropped_write_count(&self) -> u64 {
        self.writes.lock().unwrap().dropped
    }
}

impl BluetoothTransport for MockTransport {
    fn connect(&mut self) -> Result<(), TransportError> {
        if self.connected {
            return Err(TransportError::AlreadyConnected);
        }
        if self.config.chunk_size == 0 {
            return Err(TransportError::Config("chunk_size must be > 0".into()));
        }
        let mut on_data = self.on_data.take().ok_or_else(|| TransportError::Config("data callback not set".into()))?;
        let mut on_state = self.on_state.take().ok_or_else(|| TransportError::Config("state callback not set".into()))?;
        let stop = self.stop.clone();
        stop.store(false, Ordering::SeqCst);
        let config = self.config.clone();
        let join = thread::Builder::new()
            .name("mock-io".into())
            .spawn(move || {
                let mut file = match std::fs::File::open(&config.file) {
                    Ok(file) => file,
                    Err(e) => {
                        stop.store(true, Ordering::SeqCst);
                        let err = TransportError::OpenFailed(format!("{}: {e}", config.file.display()));
                        on_state(TransportEvent::Error(err));
                        return;
                    }
                };
                on_state(TransportEvent::Connected);
                let mut chunk = [0; MOCK_READ_BUFFER_SIZE];
                let chunk_size = config.chunk_size.min(chunk.len());
                loop {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let read = match file.read(&mut chunk[..chunk_size]) {
                        Ok(0) => break,
                        Ok(read) => read,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => {
                            stop.store(true, Ordering::SeqCst);
                            on_state(TransportEvent::Error(TransportError::PortLost(format!(
                                "{}: {e}", config.file.display()
                            ))));
                            on_state(TransportEvent::Disconnected);
                            return;
                        }
                    };
                    if let Err(e) = on_data(&chunk[..read]) {
                        stop.store(true, Ordering::SeqCst);
                        on_state(TransportEvent::Error(e));
                        on_state(TransportEvent::Disconnected);
                        return;
                    }
                    if !config.chunk_delay.is_zero() {
                        thread::sleep(config.chunk_delay);
                    }
                }
                // The simulated device stays connected until the upper layer disconnects it.
            })
            .map_err(|e| TransportError::OpenFailed(format!("spawn I/O thread: {e}")))?;
        self.join = Some(join);
        self.connected = true;
        Ok(())
    }

    fn disconnect(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        self.connected = false;
    }

    fn is_connected(&self) -> bool {
        self.connected && !self.stop.load(Ordering::SeqCst)
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), TransportError> {
        if !self.is_connected() {
            return Err(TransportError::NotConnected);
        }
        let mut history = self.writes.lock().unwrap();
        if bytes.len() > MOCK_WRITE_BYTE_CAPACITY {
            history.dropped = history.dropped.saturating_add(1);
            return Ok(());
        }
        while history.entries.len() >= MOCK_WRITE_CAPACITY
            || history.bytes + bytes.len() > MOCK_WRITE_BYTE_CAPACITY
        {
            let oldest = history.entries.pop_front().expect("a full history has an entry");
            history.bytes -= oldest.len();
            history.dropped = history.dropped.saturating_add(1);
        }
        history.bytes += bytes.len();
        history.entries.push_back(bytes.to_vec());
        Ok(())
    }

    fn on_data(&mut self, cb: DataCb) {
        self.on_data = Some(cb);
    }

    fn on_state(&mut self, cb: StateCb) {
        self.on_state = Some(cb);
    }

    fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for MockTransport {
    fn drop(&mut self) {
        self.disconnect();
    }
}

// ---------------------------------------------------------------------------
// Simulated firmware — answers host requests and pushes telemetry (AC-13…AC-22 demo/tests)
// ---------------------------------------------------------------------------

/// One simulated parameter. `wire_type` is the `protocol::ValueType` byte (1–7).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SimParam {
    pub value: f64,
    pub wire_type: u8,
}

impl SimParam {
    pub fn float32(value: f64) -> Self {
        Self { value, wire_type: 7 }
    }
    pub fn uint8(value: f64) -> Self {
        Self { value, wire_type: 4 }
    }
    pub fn uint16(value: f64) -> Self {
        Self { value, wire_type: 5 }
    }
}

/// Behaviour of [`SimTransport`]. Everything is explicit; there are no hidden assumptions
/// about real firmware beyond appendix A v1.2.
#[derive(Debug, Clone)]
pub struct SimConfig {
    pub name: String,
    pub proto_ver: u16,
    pub state: u8,
    pub uid: [u8; 12],
    pub fw_ver: u16,
    pub pset_ver: u32,
    pub rate_hz: u8,
    /// Parameters the simulated device knows (GET/SET/LIST).
    pub params: std::collections::BTreeMap<String, SimParam>,
    /// LIST index order (the firmware reports its parameter table order). Empty = sorted ids.
    pub order: Vec<String>,
    /// Telemetry channels pushed at `rate_hz`: 1 motor (5 values), 2 gyro (3), 3 vehicle (3).
    pub telemetry_channels: Vec<u8>,
    /// Emit telemetry / heartbeat periodically (tests turn this off for determinism).
    pub auto_telemetry: bool,
    /// Simulated answer latency.
    pub latency: Duration,
    /// Calibration duration before the 0x43 push (≤10 s by requirement).
    pub calib_delay: Duration,
    /// Firmware action de-dup by (cmd, seq) within 2 s — appendix A v1.2 §6 plan A.
    pub dedup: bool,
    /// `--persist <file>`: SAVE / PSET_VERSION write the simulated flash image here.
    pub persist: Option<PathBuf>,
    /// `--reboot`: load `persist` at start (power-on from flash).
    pub reboot: bool,
    /// `--reject <PARAM_ID>:<code>`: SET on that id answers `code`, RAM unchanged.
    pub reject: Vec<(String, u8)>,
    /// `--reject-nth <N>:<code>`: the N-th executed SET answers `code`.
    pub reject_nth: Option<(u32, u8)>,
    /// Test hook: drop the first response for this command byte (retry/dedup tests).
    pub drop_first_response: Option<u8>,
}

impl SimConfig {
    /// proto_ver the sim reports when de-dup is disabled (`--no-dedup`, plan B).
    pub const PROTO_NO_DEDUP: u16 = 0x00FF;
    /// Minimum proto_ver for firmware-side action de-dup (appendix A v1.2 §6).
    pub const PROTO_DEDUP: u16 = 0x0100;

    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            proto_ver: Self::PROTO_DEDUP,
            state: 1, // idle
            uid: [0x1A, 0x2B, 0x3C, 0x4D, 0x5E, 0x6F, 0x70, 0x81, 0x92, 0xA3, 0xB4, 0xC5],
            fw_ver: 0x0100,
            pset_ver: 1,
            rate_hz: 50,
            params: std::collections::BTreeMap::new(),
            order: Vec::new(),
            telemetry_channels: vec![1, 2],
            auto_telemetry: true,
            latency: Duration::from_millis(2),
            calib_delay: Duration::from_millis(300),
            dedup: true,
            persist: None,
            reboot: false,
            reject: Vec::new(),
            reject_nth: None,
            drop_first_response: None,
        }
    }

    /// `--reject PARAM:code`, e.g. `POS_KP:1`.
    pub fn parse_reject(spec: &str) -> Result<(String, u8), String> {
        let (id, code) = spec.rsplit_once(':').ok_or("expected PARAM_ID:code")?;
        let code = u8::from_str_radix(code.trim_start_matches("0x"), 16)
            .map_err(|_| "code must be 0x00–0xFF or 0–255 (hex)")?;
        Ok((id.trim().to_string(), code))
    }

    /// `--reject-nth N:code`.
    pub fn parse_reject_nth(spec: &str) -> Result<(u32, u8), String> {
        let (n, code) = spec.rsplit_once(':').ok_or("expected N:code")?;
        let n = n.parse::<u32>().map_err(|_| "N must be a positive integer")?;
        let code = u8::from_str_radix(code.trim_start_matches("0x"), 16)
            .map_err(|_| "code must be 0x00–0xFF or 0–255 (hex)")?;
        Ok((n, code))
    }
}

/// A transport that behaves like the firmware: it decodes requests, answers them and pushes
/// telemetry. Used by `bt-debugd --sim` and by integration tests, never in production paths.
pub struct SimTransport {
    config: SimConfig,
    connected: bool,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    tx: Option<mpsc::SyncSender<Vec<u8>>>,
    on_data: Option<DataCb>,
    on_state: Option<StateCb>,
    values: Arc<Mutex<std::collections::BTreeMap<String, SimParam>>>,
    pset_ver: Arc<Mutex<u32>>,
    rate: Arc<Mutex<u8>>,
    save_count: Arc<AtomicU32>,
    name: String,
}

impl SimTransport {
    pub fn new(config: SimConfig) -> Self {
        let name = format!("sim:{}", config.name);
        let mut values = config.params.clone();
        let mut pset_ver = config.pset_ver;
        if config.reboot {
            if let Some((flash, ver)) = config.persist.as_deref().and_then(load_flash) {
                for (id, value) in flash {
                    if let Some(slot) = values.get_mut(&id) {
                        slot.value = value;
                    }
                }
                pset_ver = ver;
            }
        }
        let values = Arc::new(Mutex::new(values));
        let pset_ver = Arc::new(Mutex::new(pset_ver));
        let rate = Arc::new(Mutex::new(config.rate_hz));
        Self {
            config,
            connected: false,
            stop: Arc::new(AtomicBool::new(false)),
            join: None,
            tx: None,
            on_data: None,
            on_state: None,
            values,
            pset_ver,
            rate,
            save_count: Arc::new(AtomicU32::new(0)),
            name,
        }
    }

    /// Current simulated RAM values (test assertions).
    pub fn values(&self) -> std::collections::BTreeMap<String, SimParam> {
        self.values.lock().unwrap().clone()
    }

    pub fn pset_version(&self) -> u32 {
        *self.pset_ver.lock().unwrap()
    }

    /// Number of SAVE commands the firmware actually executed (not de-dup replays).
    pub fn save_count(&self) -> u32 {
        self.save_count.load(Ordering::SeqCst)
    }
}

fn value_of(wire_type: u8, raw: f64) -> protocol::Value {
    use protocol::{Value, ValueType};
    match ValueType::from_byte(wire_type).unwrap_or(ValueType::Float32) {
        ValueType::Int8 => Value::Int8(raw as i8),
        ValueType::Int16 => Value::Int16(raw as i16),
        ValueType::Int32 => Value::Int32(raw as i32),
        ValueType::Uint8 => Value::Uint8(raw as u8),
        ValueType::Uint16 => Value::Uint16(raw as u16),
        ValueType::Uint32 => Value::Uint32(raw as u32),
        ValueType::Float32 => Value::Float32(raw as f32),
    }
}

/// Simulated flash image: host-side only (the real firmware layout is unknown).
fn load_flash(path: &std::path::Path) -> Option<(std::collections::BTreeMap<String, f64>, u32)> {
    let text = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let pset_ver = v.get("pset_ver")?.as_u64()? as u32;
    let mut values = std::collections::BTreeMap::new();
    for (id, value) in v.get("values")?.as_object()? {
        if let Some(f) = value.as_f64() {
            values.insert(id.clone(), f);
        }
    }
    Some((values, pset_ver))
}

/// Write the simulated flash image (`--persist`). Best effort: a failed write is not modelled
/// as a firmware result code — the host maps its own storage errors to 4001 (AC-27).
fn write_flash(
    cfg: &SimConfig,
    values: &Mutex<std::collections::BTreeMap<String, SimParam>>,
    pset_ver: u32,
) {
    let Some(path) = cfg.persist.as_ref() else { return };
    let map = values.lock().unwrap();
    let mut obj = serde_json::Map::new();
    for (id, p) in map.iter() {
        obj.insert(id.clone(), serde_json::json!(p.value));
    }
    let image = serde_json::json!({"schema": 1, "pset_ver": pset_ver, "values": obj});
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = std::path::PathBuf::from(format!("{}.tmp", path.display()));
    if std::fs::write(&tmp, serde_json::to_vec_pretty(&image).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// Firmware-side state that survives across requests (de-dup window, fault injection).
struct SimRuntime {
    calib_at: Option<std::time::Instant>,
    /// (cmd, seq) → (timestamp, encoded response) within the 2 s de-dup window.
    dedup: std::collections::HashMap<(u8, u8), (std::time::Instant, Vec<u8>)>,
    set_count: u32,
    dropped: bool,
}

/// LIST order: the configured table order first, then any extra ids in sorted order.
fn ordered_ids(
    cfg: &SimConfig,
    map: &std::collections::BTreeMap<String, SimParam>,
) -> Vec<String> {
    let mut ids: Vec<String> = cfg.order.iter().filter(|id| map.contains_key(*id)).cloned().collect();
    for id in map.keys() {
        if !ids.contains(id) {
            ids.push(id.clone());
        }
    }
    ids
}

fn handle_request(
    req: &protocol::Frame,
    cfg: &SimConfig,
    values: &Arc<Mutex<std::collections::BTreeMap<String, SimParam>>>,
    pset_ver: &Arc<Mutex<u32>>,
    rate: &Arc<Mutex<u8>>,
    save_count: &std::sync::atomic::AtomicU32,
    rt: &mut SimRuntime,
) -> Option<protocol::Frame> {
    use protocol::*;
    let seq = req.seq;
    let respond = |cmd, result, payload| Frame::response(cmd, seq, result, payload).ok();
    match req.cmd {
        CMD_HELLO => HelloInfo {
            proto_ver: cfg.proto_ver,
            state: cfg.state,
            uid: cfg.uid,
            fw_ver: cfg.fw_ver,
            pset_ver: *pset_ver.lock().unwrap(),
            rate: *rate.lock().unwrap(),
        }
        .encode_frame(seq)
        .ok(),
        CMD_PING => respond(CMD_PING, ResultCode::Accepted, encode_ping_response(cfg.state)),
        CMD_GET => match parse_get(&req.payload) {
            Ok(id) => {
                let v = values.lock().unwrap().get(id.as_str()).copied();
                match v {
                    Some(p) => respond(
                        CMD_GET,
                        ResultCode::Accepted,
                        encode_get_response(&id, value_of(p.wire_type, p.value)),
                    ),
                    None => respond(CMD_GET, ResultCode::UnsupportedParam, Vec::new()),
                }
            }
            Err(_) => respond(CMD_GET, ResultCode::FrameFormat, Vec::new()),
        },
        CMD_SET => match parse_set(&req.payload) {
            Ok((id, value)) => {
                rt.set_count += 1;
                let forced = cfg
                    .reject
                    .iter()
                    .find(|(rid, _)| rid == id.as_str())
                    .map(|(_, code)| *code)
                    .or_else(|| {
                        cfg.reject_nth
                            .filter(|(n, _)| *n == rt.set_count)
                            .map(|(_, code)| code)
                    });
                if let Some(code) = forced {
                    return respond(CMD_SET, ResultCode::from_byte_or_busy(code), Vec::new());
                }
                let mut map = values.lock().unwrap();
                match map.get_mut(id.as_str()) {
                    Some(slot) => {
                        slot.value = value.as_f64();
                        let echo = *slot;
                        drop(map);
                        if id.as_str() == "REPORT_HZ" && (1.0..=100.0).contains(&echo.value) {
                            // TODO(固件确认): REPORT_HZ 与 SET_RATE 在固件中是同一变量。
                            *rate.lock().unwrap() = echo.value as u8;
                        }
                        respond(
                            CMD_SET,
                            ResultCode::Accepted,
                            encode_set_response(&id, value_of(echo.wire_type, echo.value)),
                        )
                    }
                    None => respond(CMD_SET, ResultCode::UnsupportedParam, Vec::new()),
                }
            }
            Err(_) => respond(CMD_SET, ResultCode::FrameFormat, Vec::new()),
        },
        CMD_LIST => match parse_list_request(&req.payload) {
            Ok(index) => {
                let map = values.lock().unwrap();
                let ids = ordered_ids(cfg, &map);
                let total = ids.len() as u16;
                let item = ids
                    .get(index as usize)
                    .and_then(|id| map.get(id).map(|p| (id, *p)))
                    .and_then(|(id, p)| ParamId::new(id.clone()).ok().map(|pid| (pid, p)));
                drop(map);
                match item {
                    Some((id, p)) => {
                        let item = ListItem { total, index, id, value: value_of(p.wire_type, p.value) };
                        match encode_list_response(&item) {
                            Ok(payload) => respond(CMD_LIST, ResultCode::Accepted, payload),
                            Err(_) => respond(CMD_LIST, ResultCode::FrameFormat, Vec::new()),
                        }
                    }
                    // index ≥ total: 0x02 with no further fields (appendix A v1.2 §7).
                    None => respond(CMD_LIST, ResultCode::UnsupportedParam, Vec::new()),
                }
            }
            Err(_) => respond(CMD_LIST, ResultCode::FrameFormat, Vec::new()),
        },
        CMD_SAVE => {
            write_flash(cfg, values, *pset_ver.lock().unwrap());
            save_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            respond(CMD_SAVE, ResultCode::Accepted, Vec::new())
        }
        CMD_REPORT_RATE => match parse_report_rate(&req.payload) {
            Ok(hz) if (1..=100).contains(&hz) => {
                *rate.lock().unwrap() = hz;
                respond(CMD_REPORT_RATE, ResultCode::Accepted, encode_report_rate(hz))
            }
            _ => respond(CMD_REPORT_RATE, ResultCode::OutOfRange, Vec::new()),
        },
        CMD_PSET_VERSION => match parse_pset_version(&req.payload) {
            Ok(v) => {
                *pset_ver.lock().unwrap() = v;
                write_flash(cfg, values, v);
                respond(CMD_PSET_VERSION, ResultCode::Accepted, Vec::new())
            }
            Err(_) => respond(CMD_PSET_VERSION, ResultCode::FrameFormat, Vec::new()),
        },
        CMD_ZERO_CALIB => match req.payload.as_slice() {
            [mask] if *mask != 0 && mask & !0x07 == 0 => {
                rt.calib_at = Some(std::time::Instant::now() + cfg.calib_delay);
                respond(CMD_ZERO_CALIB, ResultCode::InProgress, Vec::new())
            }
            _ => respond(CMD_ZERO_CALIB, ResultCode::OutOfRange, Vec::new()),
        },
        _ => respond(req.cmd, ResultCode::UnknownCommand, Vec::new()),
    }
}

/// One telemetry channel's sample for simulation time `t` (seconds). Channel meanings follow
/// `config/telemetry/<model>.json`; unknown channels are simply not emitted by the sim.
/// TODO(固件确认): the real curves are the firmware's controller output, not this sine model.
fn sim_channel(ch: u8, t: f64) -> Option<Vec<f32>> {
    use std::f64::consts::PI;
    let sine = |hz: f64, phase: f64| (2.0 * PI * hz * t + phase).sin();
    Some(match ch {
        // 0x01 motor: 目标位置 / 实际位置 / 目标速度 / 实际速度 / 输出 (deg, deg, deg/s, deg/s, %)
        1 => {
            let w = 2.0 * PI * 0.25;
            vec![
                (90.0 * sine(0.25, 0.0)) as f32,
                (90.0 * sine(0.25, -0.15)) as f32,
                (90.0 * w * sine(0.25, PI / 2.0)) as f32,
                (90.0 * w * sine(0.25, PI / 2.0 - 0.15)) as f32,
                (40.0 + 30.0 * sine(0.25, 0.0)) as f32,
            ]
        }
        // 0x02 gyro: gx / gy / gz (deg/s)
        2 => vec![
            (12.0 * sine(0.9, 0.0)) as f32,
            (8.0 * sine(0.6, 1.0)) as f32,
            (30.0 * sine(0.35, 0.4)) as f32,
        ],
        // 0x03 vehicle: 速度 / 距离 / 航向 (m/s, m, deg) — TODO(固件确认) 单位
        3 => vec![
            (0.8 * sine(0.2, 0.0)) as f32,
            (0.8 * (1.0 - (2.0 * PI * 0.2 * t).cos()) / (2.0 * PI * 0.2)) as f32,
            (45.0 * sine(0.15, 0.0)) as f32,
        ],
        // Unknown channels still produce one sample so the UI's dynamic `ch0xNN.fK` path can be
        // exercised end to end (appendix A v1.2 §9 rule 3).
        _ => vec![(10.0 * sine(0.5 + ch as f64 * 0.1, 0.0)) as f32],
    })
}

impl BluetoothTransport for SimTransport {
    fn connect(&mut self) -> Result<(), TransportError> {
        if self.connected {
            return Err(TransportError::AlreadyConnected);
        }
        let cfg = self.config.clone();
        let stop = self.stop.clone();
        stop.store(false, Ordering::SeqCst);
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(256);
        self.tx = Some(tx);
        let mut on_data = self.on_data.take();
        let mut on_state = self.on_state.take();
        let values = self.values.clone();
        let pset_ver = self.pset_ver.clone();
        let rate = self.rate.clone();
        let save_count = self.save_count.clone();
        self.join = Some(thread::spawn(move || {
            use protocol::{Frame, CMD_CALIB_DONE};
            use std::time::Instant;
            if let Some(cb) = on_state.as_mut() {
                cb(TransportEvent::Connected);
            }
            let mut deframer = framing::Deframer::new();
            let mut rt = SimRuntime { calib_at: None, dedup: std::collections::HashMap::new(), set_count: 0, dropped: false };
            let started = Instant::now();
            let mut next_tick = Instant::now();
            let mut next_hb = Instant::now() + Duration::from_secs(1);
            let send = |frame: &Frame, on_data: &mut Option<DataCb>| {
                if let Ok(wire) = framing::encode(&frame.encode()) {
                    if let Some(cb) = on_data.as_mut() {
                        cb(&wire)?;
                    }
                }
                Ok::<(), TransportError>(())
            };
            let result = (|| {
                while !stop.load(Ordering::SeqCst) {
                    match rx.recv_timeout(Duration::from_millis(2)) {
                        Ok(bytes) => {
                            for frame in deframer.push(&bytes) {
                                let Ok(req) = frame else { continue };
                                let Ok(req) = Frame::decode(&req) else { continue };
                                let key = (req.cmd, req.seq);
                                // Plan A: same cmd + same seq inside 2 s → replay the cached result.
                                let cached = if cfg.dedup {
                                    rt.dedup
                                        .get(&key)
                                        .filter(|(at, _)| at.elapsed() < Duration::from_secs(2))
                                        .map(|(_, payload)| payload.clone())
                                } else {
                                    None
                                };
                                let payload = match cached {
                                    Some(payload) => Some(payload),
                                    None => {
                                        let resp = handle_request(
                                            &req, &cfg, &values, &pset_ver, &rate, &save_count, &mut rt,
                                        );
                                        let encoded = resp.map(|f| f.encode());
                                        if cfg.dedup {
                                            if let Some(payload) = &encoded {
                                                rt.dedup.insert(key, (Instant::now(), payload.clone()));
                                                if rt.dedup.len() > 512 {
                                                    rt.dedup.retain(|_, (at, _)| {
                                                        at.elapsed() < Duration::from_secs(2)
                                                    });
                                                }
                                            }
                                        }
                                        encoded
                                    }
                                };
                                if let Some(payload) = payload {
                                    if cfg.drop_first_response == Some(req.cmd) && !rt.dropped {
                                        rt.dropped = true;
                                        continue;
                                    }
                                    if !cfg.latency.is_zero() {
                                        thread::sleep(cfg.latency);
                                    }
                                    if let Ok(frame) = Frame::decode(&payload) {
                                        send(&frame, &mut on_data)?;
                                    }
                                }
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }

                    if let Some(at) = rt.calib_at {
                        if Instant::now() >= at {
                            rt.calib_at = None;
                            if let Ok(done) = Frame::device(CMD_CALIB_DONE, vec![0, 0x07]) {
                                send(&done, &mut on_data)?;
                            }
                        }
                    }

                    if cfg.auto_telemetry && Instant::now() >= next_hb {
                        next_hb = Instant::now() + Duration::from_secs(1);
                        if let Ok(hb) = Frame::device(
                            protocol::CMD_HEARTBEAT,
                            protocol::encode_heartbeat(protocol::Heartbeat { state: cfg.state }),
                        ) {
                            send(&hb, &mut on_data)?;
                        }
                    }

                    let hz = *rate.lock().unwrap();
                    let period = Duration::from_millis((1000 / hz.max(1) as u64).max(1));
                    if cfg.auto_telemetry {
                        // The receive loop is limited by the OS timer granularity (~15.6 ms on
                        // Windows), so catch up on every due tick. Timestamps follow the schedule,
                        // which keeps the average cadence exactly SET_RATE (10 s @100 Hz ≈ 1000).
                        let mut emitted = 0;
                        while Instant::now() >= next_tick && emitted < 16 {
                            let tick_at = next_tick;
                            next_tick += period;
                            emitted += 1;
                            let tick_ms = tick_at.duration_since(started).as_millis() as u32;
                            let t = tick_at.duration_since(started).as_secs_f64();
                            for ch in &cfg.telemetry_channels {
                                let Some(values_ch) = sim_channel(*ch, t) else { continue };
                                let tel = protocol::Telemetry { ch: *ch, ts_ms: tick_ms, values: values_ch };
                                if let Ok(payload) = tel.encode() {
                                    if let Ok(dev) = Frame::device(protocol::CMD_TELEMETRY, payload) {
                                        send(&dev, &mut on_data)?;
                                    }
                                }
                            }
                        }
                        if emitted == 16 {
                            // Long stall (e.g. debugger breakpoint): drop the backlog, don't burst.
                            next_tick = Instant::now() + period;
                        }
                    }
                }
                Ok::<(), TransportError>(())
            })();
            stop.store(true, Ordering::SeqCst);
            if let Err(error) = result {
                if let Some(cb) = on_state.as_mut() {
                    cb(TransportEvent::Error(error));
                }
            }
            if let Some(cb) = on_state.as_mut() {
                cb(TransportEvent::Disconnected);
            }
        }));
        self.connected = true;
        Ok(())
    }

    fn disconnect(&mut self) {
        if !self.connected {
            return;
        }
        self.stop.store(true, Ordering::SeqCst);
        self.tx = None;
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        self.connected = false;
    }

    fn is_connected(&self) -> bool {
        self.connected && !self.stop.load(Ordering::SeqCst)
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), TransportError> {
        match &self.tx {
            Some(tx) if self.is_connected() => tx
                .send(bytes.to_vec())
                .map_err(|e| TransportError::WriteFailed(e.to_string())),
            _ => Err(TransportError::NotConnected),
        }
    }

    fn on_data(&mut self, cb: DataCb) {
        self.on_data = Some(cb);
    }

    fn on_state(&mut self, cb: StateCb) {
        self.on_state = Some(cb);
    }

    fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for SimTransport {
    fn drop(&mut self) {
        self.disconnect();
    }
}

// ---------------------------------------------------------------------------
// Factory — switching models touches only this, never the business layer (AC-04)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum TransportKind {
    Spp { port: String, params: SerialParams },
    Ble { config: BleConfig },
    Mock { config: MockConfig },
}

pub fn create(kind: TransportKind) -> Box<dyn BluetoothTransport> {
    match kind {
        TransportKind::Spp { port, params } => Box::new(SppTransport::new(port, params)),
        TransportKind::Ble { config } => Box::new(BleTransport::new(config)),
        TransportKind::Mock { config } => Box::new(MockTransport::new(config)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;
    use std::time::Instant;

    fn temp_stream(contents: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stream.bin");
        std::fs::write(&path, contents).unwrap();
        (dir, path)
    }

    #[test]
    fn mock_replays_all_bytes_in_chunks() {
        let data: Vec<u8> = (0..=255).cycle().take(1000).collect();
        let (_dir, path) = temp_stream(&data);
        let mut cfg = MockConfig::new(path);
        cfg.chunk_size = 13;
        cfg.chunk_delay = Duration::ZERO;
        let mut t = MockTransport::new(cfg);
        let (tx, rx) = channel::<Vec<u8>>();
        let (stx, srx) = channel::<TransportEvent>();
        t.on_data(Box::new(move |b| {
            tx.send(b.to_vec()).unwrap();
            Ok(())
        }));
        t.on_state(Box::new(move |e| {
            let _ = stx.send(e);
        }));
        t.connect().unwrap();
        assert!(matches!(srx.recv_timeout(Duration::from_secs(2)).unwrap(), TransportEvent::Connected));
        let mut got = Vec::new();
        while let Ok(chunk) = rx.recv_timeout(Duration::from_millis(300)) {
            got.extend(chunk);
        }
        assert_eq!(got, data);
        assert!(t.is_connected());
        t.disconnect();
        assert!(!t.is_connected());
    }

    #[test]
    fn mock_caps_large_configured_chunks_at_the_fixed_buffer_size() {
        let data: Vec<u8> = (0..=255).cycle().take(MOCK_READ_BUFFER_SIZE * 3 + 17).collect();
        let (_dir, path) = temp_stream(&data);
        let mut cfg = MockConfig::new(path);
        cfg.chunk_size = usize::MAX;
        cfg.chunk_delay = Duration::ZERO;
        let mut transport = MockTransport::new(cfg);
        let (tx, rx) = channel();
        transport.on_data(Box::new(move |chunk| {
            assert!(chunk.len() <= MOCK_READ_BUFFER_SIZE);
            tx.send(chunk.to_vec()).unwrap();
            Ok(())
        }));
        transport.on_state(Box::new(|_| {}));
        transport.connect().unwrap();
        let actual: Vec<u8> = rx.iter().flatten().collect();
        assert_eq!(actual, data);
        assert!(transport.is_connected(), "EOF keeps mock transport connected");
        transport.disconnect();
    }

    #[test]
    fn mock_reads_later_chunks_from_the_file_during_replay() {
        let (_dir, path) = temp_stream(b"first part");
        let mut cfg = MockConfig::new(&path);
        cfg.chunk_size = 5;
        cfg.chunk_delay = Duration::ZERO;
        let mut transport = MockTransport::new(cfg);
        let (tx, rx) = channel();
        let (resume_tx, resume_rx) = channel();
        let mut first = true;
        transport.on_data(Box::new(move |chunk| {
            tx.send(chunk.to_vec()).unwrap();
            if first {
                first = false;
                resume_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            }
            Ok(())
        }));
        transport.on_state(Box::new(|_| {}));
        transport.connect().unwrap();
        let mut actual = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b" appended").unwrap();
        file.sync_all().unwrap();
        resume_tx.send(()).unwrap();
        actual.extend(rx.iter().flatten());
        assert_eq!(actual, b"first part appended");
        transport.disconnect();
    }

    #[test]
    fn mock_callback_failure_stops_replay_and_reports_disconnect() {
        let (_dir, path) = temp_stream(b"more than one chunk");
        let mut cfg = MockConfig::new(path);
        cfg.chunk_size = 1;
        cfg.chunk_delay = Duration::ZERO;
        let mut transport = MockTransport::new(cfg);
        let calls = Arc::new(AtomicU32::new(0));
        let callback_calls = calls.clone();
        transport.on_data(Box::new(move |_| {
            callback_calls.fetch_add(1, Ordering::SeqCst);
            Err(TransportError::PortLost("upstream queue is full".into()))
        }));
        let (tx, rx) = channel();
        transport.on_state(Box::new(move |event| { tx.send(event).unwrap(); }));
        transport.connect().unwrap();
        assert!(matches!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), TransportEvent::Connected));
        assert!(matches!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), TransportEvent::Error(TransportError::PortLost(_))));
        assert!(matches!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), TransportEvent::Disconnected));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!transport.is_connected());
        assert!(matches!(transport.write(b"ignored"), Err(TransportError::NotConnected)));
        transport.disconnect();
    }

    #[test]
    fn mock_records_writes_and_refuses_when_not_connected() {
        let (_dir, path) = temp_stream(b"");
        let mut t = MockTransport::new(MockConfig::new(path));
        assert!(matches!(t.write(b"x"), Err(TransportError::NotConnected)));
        t.on_data(Box::new(|_| Ok(())));
        t.on_state(Box::new(|_| {}));
        t.connect().unwrap();
        t.write(b"abc").unwrap();
        t.write(b"def").unwrap();
        assert_eq!(t.writes(), vec![b"abc".to_vec(), b"def".to_vec()]);
        t.disconnect();
    }

    #[test]
    fn mock_write_history_retains_the_most_recent_entries() {
        let (_dir, path) = temp_stream(b"");
        let mut transport = MockTransport::new(MockConfig::new(path));
        transport.on_data(Box::new(|_| Ok(())));
        transport.on_state(Box::new(|_| {}));
        transport.connect().unwrap();
        for value in 0..MOCK_WRITE_CAPACITY + 3 {
            transport.write(&(value as u32).to_be_bytes()).unwrap();
        }
        let expected: Vec<Vec<u8>> = (3..MOCK_WRITE_CAPACITY + 3)
            .map(|value| (value as u32).to_be_bytes().to_vec())
            .collect();
        assert_eq!(transport.writes(), expected);
        assert_eq!(transport.dropped_write_count(), 3);
        transport.disconnect();
    }

    #[test]
    fn mock_write_history_enforces_the_byte_budget_and_preserves_complete_writes() {
        let (_dir, path) = temp_stream(b"");
        let mut transport = MockTransport::new(MockConfig::new(path));
        transport.on_data(Box::new(|_| Ok(())));
        transport.on_state(Box::new(|_| {}));
        transport.connect().unwrap();
        transport.write(&vec![1; MOCK_WRITE_BYTE_CAPACITY / 2]).unwrap();
        let recent = vec![2; MOCK_WRITE_BYTE_CAPACITY / 2];
        transport.write(&recent).unwrap();
        transport.write(b"latest").unwrap();
        assert_eq!(transport.writes(), vec![recent, b"latest".to_vec()]);
        assert_eq!(transport.dropped_write_count(), 1);

        let retained = transport.writes();
        transport.write(&vec![3; MOCK_WRITE_BYTE_CAPACITY + 1]).unwrap();
        assert_eq!(transport.writes(), retained);
        assert_eq!(transport.dropped_write_count(), 2);
        assert!(transport.is_connected(), "omitting diagnostic history does not fail a write");
        transport.disconnect();
    }

    #[test]
    fn factory_returns_working_mock_behind_trait_object() {
        // AC-04: the upper layer only sees BluetoothTransport; swapping the model adapter
        // (SPP <-> mock) never changes session/business code.
        let (_dir, path) = temp_stream(b"hello");
        let mut boxed: Box<dyn BluetoothTransport> =
            create(TransportKind::Mock { config: MockConfig::new(path) });
        let (tx, rx) = channel::<Vec<u8>>();
        boxed.on_data(Box::new(move |b| {
            tx.send(b.to_vec()).unwrap();
            Ok(())
        }));
        boxed.on_state(Box::new(|_| {}));
        boxed.connect().unwrap();
        let got: Vec<u8> = (0..5).filter_map(|_| rx.recv_timeout(Duration::from_millis(300)).ok()).flatten().collect();
        assert_eq!(got, b"hello");
        boxed.disconnect();
    }

    #[test]
    fn spp_reports_error_for_nonexistent_port() {
        let mut t = SppTransport::new("COM_DOES_NOT_EXIST_9999", SerialParams { connect_timeout: Duration::from_secs(2), ..Default::default() });
        let (tx, rx) = channel::<TransportEvent>();
        t.on_data(Box::new(|_| Ok(())));
        t.on_state(Box::new(move |e| {
            let _ = tx.send(e);
        }));
        let start = Instant::now();
        let result = t.connect();
        assert!(result.is_err(), "expected open failure for a nonexistent port");
        assert!(start.elapsed() <= Duration::from_secs(3));
        // Either the synchronous wait returned the error, or the state callback did.
        if let Ok(ev) = rx.recv_timeout(Duration::from_millis(500)) {
            assert!(matches!(ev, TransportEvent::Error(_)));
        }
        t.disconnect();
    }

    #[test]
    fn serial_defaults_match_r23() {
        let p = SerialParams::default();
        assert_eq!(p.baud, 115_200);
    }

    #[test]
    fn bounded_write_queue_reports_full_closed_and_oversized_writes() {
        assert_eq!(WRITE_QUEUE_CAPACITY, 32);
        assert_eq!(ESTOP_QUEUE_CAPACITY, 8);
        let (tx, rx) = mpsc::sync_channel(1);
        try_queue_write(&tx, b"first").unwrap();
        let error = try_queue_write(&tx, b"second").unwrap_err();
        assert!(matches!(error, TransportError::WriteFailed(message) if message.contains("full")));
        assert_eq!(rx.try_recv().unwrap(), b"first");

        let (closed_tx, closed_rx) = mpsc::sync_channel(1);
        drop(closed_rx);
        assert!(matches!(try_queue_write(&closed_tx, b"closed"), Err(TransportError::PortLost(_))));

        let (sized_tx, sized_rx) = mpsc::sync_channel(1);
        let too_large = vec![0; MAX_WRITE_SIZE + 1];
        assert!(matches!(try_queue_write(&sized_tx, &too_large), Err(TransportError::WriteFailed(_))));
        assert!(matches!(sized_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    #[test]
    fn spp_estop_selection_discards_pending_normal_frames() {
        let (write_tx, write_rx) = mpsc::sync_channel(4);
        let (estop_tx, estop_rx) = mpsc::sync_channel(2);
        write_tx.send(b"old motion 1".to_vec()).unwrap();
        write_tx.send(b"old motion 2".to_vec()).unwrap();
        estop_tx.send(b"urgent estop".to_vec()).unwrap();

        assert_eq!(take_spp_estop_and_clear_pending(&estop_rx, &write_rx).unwrap(), b"urgent estop");
        assert!(matches!(write_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        assert!(matches!(estop_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    #[test]
    fn sim_answers_hello_and_set_through_the_wire() {
        use protocol::{Frame, CMD_HELLO, CMD_SET, ResultCode};
        let mut cfg = SimConfig::new("unit");
        cfg.auto_telemetry = false;
        cfg.params.insert("POS_KP".into(), SimParam::float32(2.4));
        let mut t = SimTransport::new(cfg);
        let (tx, rx) = channel::<Vec<u8>>();
        t.on_data(Box::new(move |b| {
            let _ = tx.send(b.to_vec());
            Ok(())
        }));
        t.connect().expect("connect");
        let hello = Frame::request(CMD_HELLO, 1, Vec::new()).unwrap();
        t.write(&framing::encode(&hello.encode()).unwrap()).unwrap();
        let wire = rx.recv_timeout(Duration::from_secs(2)).expect("hello response");
        let mut d = framing::Deframer::new();
        let l2 = d.push(&wire).into_iter().next().unwrap().unwrap();
        let resp = Frame::decode(&l2).unwrap();
        assert_eq!(resp.cmd, CMD_HELLO);
        assert_eq!(resp.result, Some(ResultCode::Accepted));
        assert_eq!(resp.seq, 1);

        let set = Frame::request(
            CMD_SET,
            2,
            protocol::encode_set(
                &protocol::ParamId::new("POS_KP").unwrap(),
                protocol::Value::Float32(3.5),
            ),
        )
        .unwrap();
        t.write(&framing::encode(&set.encode()).unwrap()).unwrap();
        let wire = rx.recv_timeout(Duration::from_secs(2)).expect("set response");
        let l2 = d.push(&wire).into_iter().next().unwrap().unwrap();
        let resp = Frame::decode(&l2).unwrap();
        assert_eq!(resp.result, Some(ResultCode::Accepted));
        assert!((t.values()["POS_KP"].value - 3.5).abs() < 1e-6);
        t.disconnect();
    }

    #[test]
    fn sim_callback_failure_stops_responses_and_telemetry() {
        for auto_telemetry in [false, true] {
            let mut cfg = SimConfig::new("callback-failure");
            cfg.auto_telemetry = auto_telemetry;
            let mut transport = SimTransport::new(cfg);
            let calls = Arc::new(AtomicU32::new(0));
            let callback_calls = calls.clone();
            transport.on_data(Box::new(move |_| {
                callback_calls.fetch_add(1, Ordering::SeqCst);
                Err(TransportError::PortLost("upstream queue is full".into()))
            }));
            let (tx, rx) = channel();
            transport.on_state(Box::new(move |event| { tx.send(event).unwrap(); }));
            transport.connect().unwrap();
            assert!(matches!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), TransportEvent::Connected));
            if !auto_telemetry {
                let request = protocol::Frame::request(protocol::CMD_HELLO, 1, Vec::new()).unwrap();
                transport.write(&framing::encode(&request.encode()).unwrap()).unwrap();
            }
            assert!(matches!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), TransportEvent::Error(TransportError::PortLost(_))));
            assert!(matches!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), TransportEvent::Disconnected));
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert!(!transport.is_connected());
            assert!(matches!(transport.write(b"ignored"), Err(TransportError::NotConnected)));
            transport.disconnect();
        }
    }

    #[test]
    fn list_ports_does_not_panic() {
        let ports = list_ports().expect("enumerating ports should succeed on Windows");
        for p in ports {
            assert!(!p.port_name.is_empty());
        }
    }
}
