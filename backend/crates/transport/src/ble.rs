//! BLE GATT transport for transparent modules such as the DX-BT24 family.
//!
//! The module is a *stream*: the MCU writes COBS frames into the module's UART and the module
//! forwards them as GATT notifications; writes from the host arrive on the MCU's UART as bytes.
//! Frame boundaries are therefore not preserved — the single L1 deframer upstream handles
//! splitting and re-joining, exactly as it does for SPP.
//!
//! Defaults follow the DX-BT24 manual v2.4: service `FFE0`, notify+write `FFE1`, write `FFE2`.
//! A module with different UUIDs can override all three.
//!
//! btleplug is async while [`BluetoothTransport`] is not, so this transport owns one OS thread
//! with a current-thread runtime, like `SppTransport` does for the serial port.

use crate::{
    BluetoothTransport, DataCb, StateCb, TransportError, TransportEvent,
    ESTOP_QUEUE_CAPACITY, WRITE_QUEUE_CAPACITY, try_queue_write, validate_write_size,
};
use btleplug::api::{
    Central, CharPropFlags, Manager as _, Peripheral as _, ScanFilter, WriteType,
};
use btleplug::platform::{Manager, Peripheral};
use futures_util::StreamExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tokio::sync::mpsc as tokio_mpsc;
use uuid::Uuid;

fn try_queue_estop_write(tx: &tokio_mpsc::Sender<Vec<u8>>, bytes: &[u8]) -> Result<(), TransportError> {
    validate_write_size(bytes)?;
    tx.try_send(bytes.to_vec()).map_err(|error| match error {
        tokio_mpsc::error::TrySendError::Full(_) => TransportError::WriteFailed("BLE estop queue is full".into()),
        tokio_mpsc::error::TrySendError::Closed(_) => TransportError::PortLost("BLE writer stopped".into()),
    })
}

/// Well-known 16-bit UUIDs are advertised as `0000xxxx-0000-1000-8000-00805f9b34fb`.
pub const fn sig_uuid(short: u16) -> Uuid {
    Uuid::from_u128(0x0000_0000_0000_1000_8000_0080_5f9b_34fb | ((short as u128) << 96))
}

pub const BT24_SERVICE: u16 = 0xFFE0;
pub const BT24_NOTIFY: u16 = 0xFFE1;
pub const BT24_WRITE: u16 = 0xFFE1;
/// The module's second, write-only channel.
pub const BT24_WRITE_ONLY: u16 = 0xFFE2;

/// How to find and talk to one BLE module.
#[derive(Debug, Clone)]
pub struct BleConfig {
    /// Match by advertised name (exact, case-sensitive). Either this or `address` is required.
    pub name: Option<String>,
    /// Match by MAC address, e.g. `00:11:22:33:44:55` (case/separators ignored).
    pub address: Option<String>,
    pub service: Uuid,
    pub notify: Uuid,
    pub write: Uuid,
    /// Total time allowed for adapter + scan + connect + service discovery.
    pub connect_timeout: Duration,
    /// How long to keep scanning for the module before giving up.
    pub scan_timeout: Duration,
    /// Pause between GATT writes. BLE without-response writes are dropped if sent faster than
    /// the connection interval; 6 ms keeps a 50 Hz telemetry stream intact.
    pub chunk_delay: Duration,
}

impl Default for BleConfig {
    fn default() -> Self {
        Self {
            name: None,
            address: None,
            service: sig_uuid(BT24_SERVICE),
            notify: sig_uuid(BT24_NOTIFY),
            write: sig_uuid(BT24_WRITE),
            connect_timeout: Duration::from_secs(15),
            scan_timeout: Duration::from_secs(8),
            chunk_delay: Duration::from_millis(6),
        }
    }
}

impl BleConfig {
    /// `target` is either an address (`00:11:22:…`, or 12 hex digits) or a device name.
    pub fn from_target(target: &str) -> Self {
        let mut cfg = Self::default();
        if is_mac(target) {
            cfg.address = Some(target.to_string());
        } else {
            cfg.name = Some(target.to_string());
        }
        cfg
    }

    pub fn describe(&self) -> String {
        match (&self.name, &self.address) {
            (Some(n), _) => format!("ble:{n}"),
            (_, Some(a)) => format!("ble:{a}"),
            _ => "ble:<unset>".to_string(),
        }
    }
}

/// True for `AA:BB:CC:DD:EE:FF`, `AABBCCDDEEFF` and the dashed forms.
pub fn is_mac(s: &str) -> bool {
    let hex: String = s.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    let others_ok = s
        .chars()
        .all(|c| c.is_ascii_hexdigit() || matches!(c, ':' | '-' | '.'));
    hex.len() == 12 && others_ok
}

fn mac_key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_hexdigit())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// One discovered peripheral, as shown by `bt-debugd ble-scan` and the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BleDeviceInfo {
    pub name: Option<String>,
    pub address: String,
    pub rssi: Option<i16>,
    /// The module advertises one of the UUIDs we look for (best-effort; not all modules do).
    pub advertises_service: bool,
}

/// Scan for `timeout` and return everything the adapter has seen.
pub fn list_ble_devices(timeout: Duration) -> Result<Vec<BleDeviceInfo>, TransportError> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| TransportError::Config(format!("create BLE runtime: {e}")))?;
    rt.block_on(async move {
        let manager = Manager::new()
            .await
            .map_err(|e| TransportError::BleOpenFailed(format!("BLE adapter manager: {e}")))?;
        let adapter = manager
            .adapters()
            .await
            .map_err(|e| TransportError::BleOpenFailed(format!("list BLE adapters: {e}")))?
            .into_iter()
            .next()
            .ok_or_else(|| TransportError::BleOpenFailed("没有可用的蓝牙适配器".into()))?;
        adapter
            .start_scan(ScanFilter::default())
            .await
            .map_err(|e| TransportError::BleOpenFailed(format!("start BLE scan: {e}")))?;
        tokio::time::sleep(timeout).await;
        let peripherals = adapter
            .peripherals()
            .await
            .map_err(|e| TransportError::BleOpenFailed(format!("list BLE peripherals: {e}")))?;
        let mut out = Vec::new();
        for p in peripherals {
            let props = p.properties().await.ok().flatten();
            let name = props
                .as_ref()
                .and_then(|x| x.local_name.clone().or_else(|| x.advertisement_name.clone()));
            let rssi = props.as_ref().and_then(|x| x.rssi);
            let advertises_service = props
                .as_ref()
                .map(|x| {
                    x.services
                        .iter()
                        .any(|u| *u == sig_uuid(BT24_SERVICE) || *u == sig_uuid(0xFFE1))
                })
                .unwrap_or(false);
            out.push(BleDeviceInfo {
                name,
                address: p.address().to_string(),
                rssi,
                advertises_service,
            });
        }
        let _ = adapter.stop_scan().await;
        out.sort_by(|a, b| b.advertises_service.cmp(&a.advertises_service).then(a.address.cmp(&b.address)));
        Ok(out)
    })
}

pub struct BleTransport {
    config: BleConfig,
    connected: bool,
    stop: Arc<AtomicBool>,
    write_tx: Option<SyncSender<Vec<u8>>>,
    /// Highest-priority channel for the `0x31` estop, consumed ahead of `write_tx`.
    estop_tx: Option<tokio_mpsc::Sender<Vec<u8>>>,
    join: Option<JoinHandle<()>>,
    on_data: Option<DataCb>,
    on_state: Option<StateCb>,
    name: String,
}

impl BleTransport {
    pub fn new(config: BleConfig) -> Self {
        let name = config.describe();
        Self {
            config,
            connected: false,
            stop: Arc::new(AtomicBool::new(false)),
            write_tx: None,
            estop_tx: None,
            join: None,
            on_data: None,
            on_state: None,
            name,
        }
    }

    /// Bytes are split into MTU-sized chunks; exposed for tests.
    pub fn chunk_len(mtu: u16) -> usize {
        // ATT header is 3 bytes; never go below the 20-byte default payload.
        (mtu as usize).saturating_sub(3).max(20)
    }
}

impl BluetoothTransport for BleTransport {
    fn connect(&mut self) -> Result<(), TransportError> {
        if self.connected {
            return Err(TransportError::AlreadyConnected);
        }
        if self.config.name.is_none() && self.config.address.is_none() {
            return Err(TransportError::Config("BLE 需要设备名称或 MAC 地址".into()));
        }
        let mut on_data = self
            .on_data
            .take()
            .ok_or_else(|| TransportError::Config("data callback not set".into()))?;
        let mut on_state = self
            .on_state
            .take()
            .ok_or_else(|| TransportError::Config("state callback not set".into()))?;
        let stop = self.stop.clone();
        stop.store(false, Ordering::SeqCst);
        let (write_tx, write_rx) = mpsc::sync_channel::<Vec<u8>>(WRITE_QUEUE_CAPACITY);
        let (estop_tx, estop_rx) = tokio_mpsc::channel::<Vec<u8>>(ESTOP_QUEUE_CAPACITY);
        let (open_tx, open_rx) = mpsc::channel::<Result<(), TransportError>>();
        self.write_tx = Some(write_tx);
        self.estop_tx = Some(estop_tx);

        let cfg = self.config.clone();
        let thread_name = format!("ble-io-{}", self.name);
        let join = thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        let err = TransportError::Config(format!("create BLE runtime: {e}"));
                        let _ = open_tx.send(Err(err.clone()));
                        on_state(TransportEvent::Error(err));
                        return;
                    }
                };
                rt.block_on(run(
                    cfg,
                    stop,
                    write_rx,
                    estop_rx,
                    open_tx,
                    &mut on_data,
                    &mut on_state,
                ));
            })
            .map_err(|e| TransportError::BleOpenFailed(format!("spawn BLE thread: {e}")))?;
        self.join = Some(join);

        match open_rx.recv_timeout(self.config.connect_timeout) {
            Ok(Ok(())) => {
                self.connected = true;
                Ok(())
            }
            Ok(Err(e)) => {
                self.stop.store(true, Ordering::SeqCst);
                Err(e)
            }
            Err(_) => {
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
        try_queue_estop_write(tx, bytes)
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

impl Drop for BleTransport {
    fn drop(&mut self) {
        self.disconnect();
    }
}

async fn run(
    cfg: BleConfig,
    stop: Arc<AtomicBool>,
    write_rx: mpsc::Receiver<Vec<u8>>,
    mut estop_rx: tokio_mpsc::Receiver<Vec<u8>>,
    open_tx: mpsc::Sender<Result<(), TransportError>>,
    on_data: &mut DataCb,
    on_state: &mut StateCb,
) {
    macro_rules! fail {
        ($err:expr) => {{
            let err: TransportError = $err;
            stop.store(true, Ordering::SeqCst);
            let _ = open_tx.send(Err(err.clone()));
            on_state(TransportEvent::Error(err));
            return;
        }};
    }

    let manager = match Manager::new().await {
        Ok(m) => m,
        Err(e) => fail!(TransportError::BleOpenFailed(format!("BLE adapter manager: {e}"))),
    };
    let adapter = match manager.adapters().await {
        Ok(a) => match a.into_iter().next() {
            Some(a) => a,
            None => fail!(TransportError::BleOpenFailed("没有可用的蓝牙适配器".into())),
        },
        Err(e) => fail!(TransportError::BleOpenFailed(format!("list BLE adapters: {e}"))),
    };
    if let Err(e) = adapter.start_scan(ScanFilter::default()).await {
        fail!(TransportError::BleOpenFailed(format!("start BLE scan: {e}")));
    }

    let want_mac = cfg.address.as_deref().map(mac_key);
    let mut found: Option<Peripheral> = None;
    let deadline = tokio::time::Instant::now() + cfg.scan_timeout;
    while tokio::time::Instant::now() < deadline && found.is_none() {
        if stop.load(Ordering::SeqCst) {
            let _ = adapter.stop_scan().await;
            let _ = open_tx.send(Err(TransportError::ConnectTimeout));
            return;
        }
        match adapter.peripherals().await {
            Ok(list) => {
                for p in list {
                    let props = p.properties().await.ok().flatten();
                    let name = props
                        .as_ref()
                        .and_then(|x| x.local_name.clone().or_else(|| x.advertisement_name.clone()));
                    let mac_ok = want_mac
                        .as_deref()
                        .map(|w| mac_key(&p.address().to_string()) == w)
                        .unwrap_or(false);
                    let name_ok = cfg.name.as_deref().map(|w| name.as_deref() == Some(w)).unwrap_or(false);
                    if mac_ok || name_ok {
                        found = Some(p);
                        break;
                    }
                }
            }
            Err(e) => {
                let _ = adapter.stop_scan().await;
                fail!(TransportError::BleOpenFailed(format!("list BLE peripherals: {e}")));
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let _ = adapter.stop_scan().await;

    let Some(peripheral) = found else {
        let target = cfg.describe();
        fail!(TransportError::BleOpenFailed(format!(
            "扫描超时，未发现 {target}（确认模块上电、未被其他主机连接、名称/MAC 正确）"
        )));
    };

    if let Err(e) = peripheral.connect().await {
        fail!(TransportError::BleOpenFailed(format!("BLE 连接失败: {e}")));
    }
    if let Err(e) = peripheral.discover_services().await {
        let _ = peripheral.disconnect().await;
        fail!(TransportError::BleOpenFailed(format!("GATT 服务发现失败: {e}")));
    }

    let chars = peripheral.characteristics();
    let notify_char = match chars.iter().find(|c| c.uuid == cfg.notify).cloned() {
        Some(c) => c,
        None => {
            let _ = peripheral.disconnect().await;
            fail!(TransportError::BleOpenFailed(format!(
                "未找到通知通道 {}（服务 {}）；该模块可能使用其他 UUID，用 --ble-notify 覆盖",
                cfg.notify, cfg.service
            )));
        }
    };
    let write_char = match chars.iter().find(|c| c.uuid == cfg.write).cloned() {
        Some(c) => c,
        None => {
            let _ = peripheral.disconnect().await;
            fail!(TransportError::BleOpenFailed(format!(
                "未找到写入通道 {}；用 --ble-write 覆盖",
                cfg.write
            )));
        }
    };
    if !notify_char.properties.contains(CharPropFlags::NOTIFY)
        && !notify_char.properties.contains(CharPropFlags::INDICATE)
    {
        let _ = peripheral.disconnect().await;
        fail!(TransportError::BleOpenFailed(format!(
            "通道 {} 不支持通知（属性 {:?}）",
            cfg.notify, notify_char.properties
        )));
    }

    if let Err(e) = peripheral.subscribe(&notify_char).await {
        let _ = peripheral.disconnect().await;
        fail!(TransportError::BleOpenFailed(format!("订阅通知失败: {e}")));
    }

    let chunk = BleTransport::chunk_len(peripheral.mtu());
    let use_response = write_char.properties.contains(CharPropFlags::WRITE)
        && !write_char.properties.contains(CharPropFlags::WRITE_WITHOUT_RESPONSE);
    let write_type = if use_response {
        WriteType::WithResponse
    } else {
        WriteType::WithoutResponse
    };

    let mut notifications = match peripheral.notifications().await {
        Ok(n) => n,
        Err(e) => {
            let _ = peripheral.disconnect().await;
            fail!(TransportError::BleOpenFailed(format!("打开通知流失败: {e}")));
        }
    };

    let _ = open_tx.send(Ok(()));
    on_state(TransportEvent::Connected);

    // One frame → MTU-sized GATT writes; a write failure tears the link down (unchanged).
    macro_rules! write_frame {
        ($frame:expr) => {{
            for part in $frame.chunks(chunk) {
                if let Err(e) = peripheral.write(&write_char, part, write_type).await {
                    stop.store(true, Ordering::SeqCst);
                    on_state(TransportEvent::Error(TransportError::WriteFailed(e.to_string())));
                    let _ = peripheral.disconnect().await;
                    on_state(TransportEvent::Disconnected);
                    return;
                }
                if !cfg.chunk_delay.is_zero() {
                    tokio::time::sleep(cfg.chunk_delay).await;
                }
            }
        }};
    }

    let mut last_poll = tokio::time::Instant::now();
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        // Highest priority: an estop jumps the queue and drops the queued (motion) frames.
        if let Ok(frame) = estop_rx.try_recv() {
            while write_rx.try_recv().is_ok() {}
            write_frame!(frame);
            continue;
        }
        if let Ok(frame) = write_rx.try_recv() {
            write_frame!(frame);
            continue;
        }
        tokio::select! {
            // `biased;` polls top-to-bottom, so an estop always wins over a notification or
            // the idle tick.
            biased;
            maybe_estop = estop_rx.recv() => {
                if let Some(frame) = maybe_estop {
                    while write_rx.try_recv().is_ok() {}
                    write_frame!(frame);
                }
            }
            maybe = notifications.next() => {
                if let Some(n) = maybe {
                    if let Err(e) = on_data(&n.value) {
                        stop.store(true, Ordering::SeqCst);
                        on_state(TransportEvent::Error(e));
                        let _ = peripheral.disconnect().await;
                        on_state(TransportEvent::Disconnected);
                        return;
                    }
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
        if last_poll.elapsed() >= Duration::from_secs(1) {
            last_poll = tokio::time::Instant::now();
            if !peripheral.is_connected().await.unwrap_or(false) {
                stop.store(true, Ordering::SeqCst);
                on_state(TransportEvent::Disconnected);
                return;
            }
        }
    }

    let _ = peripheral.disconnect().await;
    on_state(TransportEvent::Disconnected);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estop_queue_is_bounded_and_reports_full_closed_and_oversized_writes() {
        assert_eq!(ESTOP_QUEUE_CAPACITY, 8);
        let (tx, mut rx) = tokio_mpsc::channel(1);
        try_queue_estop_write(&tx, b"estop 1").unwrap();
        let error = try_queue_estop_write(&tx, b"estop 2").unwrap_err();
        assert!(matches!(error, TransportError::WriteFailed(message) if message.contains("full")));
        assert_eq!(rx.try_recv().unwrap(), b"estop 1");

        let (closed_tx, closed_rx) = tokio_mpsc::channel(1);
        drop(closed_rx);
        assert!(matches!(try_queue_estop_write(&closed_tx, b"closed"), Err(TransportError::PortLost(_))));

        let (sized_tx, mut sized_rx) = tokio_mpsc::channel(1);
        let too_large = vec![0; crate::MAX_WRITE_SIZE + 1];
        assert!(matches!(try_queue_estop_write(&sized_tx, &too_large), Err(TransportError::WriteFailed(_))));
        assert!(matches!(sized_rx.try_recv(), Err(tokio_mpsc::error::TryRecvError::Empty)));
    }

    #[test]
    fn sig_uuid_matches_the_16_bit_expansion() {
        assert_eq!(
            sig_uuid(0xFFE1).to_string(),
            "0000ffe1-0000-1000-8000-00805f9b34fb"
        );
    }

    #[test]
    fn target_is_split_into_mac_or_name() {
        let by_mac = BleConfig::from_target("00:11:22:33:44:55");
        assert_eq!(by_mac.address.as_deref(), Some("00:11:22:33:44:55"));
        assert!(by_mac.name.is_none());

        let by_flat_mac = BleConfig::from_target("001122334455");
        assert!(by_flat_mac.address.is_some());

        let by_name = BleConfig::from_target("BT24");
        assert_eq!(by_name.name.as_deref(), Some("BT24"));
        assert!(by_name.address.is_none());
    }

    #[test]
    fn mac_detection_rejects_names_that_look_hexish() {
        assert!(!is_mac("BT24"));
        assert!(!is_mac("bt24-m"));
        assert!(!is_mac("00:11:22:33:44"));
        assert!(is_mac("AA-BB-CC-DD-EE-FF"));
        assert!(is_mac("aa:bb:cc:dd:ee:ff"));
    }

    #[test]
    fn chunk_len_respects_att_overhead() {
        assert_eq!(BleTransport::chunk_len(23), 20);
        assert_eq!(BleTransport::chunk_len(247), 244);
        // A malformed/too-small MTU must not produce a zero-length chunk loop.
        assert_eq!(BleTransport::chunk_len(0), 20);
        assert_eq!(BleTransport::chunk_len(2), 20);
    }

    #[test]
    fn defaults_follow_the_bt24_manual() {
        let cfg = BleConfig::default();
        assert_eq!(cfg.service, sig_uuid(BT24_SERVICE));
        assert_eq!(cfg.notify, sig_uuid(BT24_NOTIFY));
        assert_eq!(cfg.write, sig_uuid(BT24_WRITE));
    }

    #[test]
    fn writes_before_connect_are_rejected() {
        let mut t = BleTransport::new(BleConfig::from_target("BT24"));
        assert!(matches!(t.write(b"x"), Err(TransportError::NotConnected)));
    }

    #[test]
    fn connect_requires_a_target() {
        let mut t = BleTransport::new(BleConfig::default());
        t.on_data(Box::new(|_| Ok(())));
        t.on_state(Box::new(|_| {}));
        assert!(matches!(t.connect(), Err(TransportError::Config(_))));
    }
}
