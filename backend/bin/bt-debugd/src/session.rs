//! Device session: owns the transport behind `Box<dyn BluetoothTransport>` and the state
//! machine. Business code above this module never names SPP or mock (AC-04).

use crate::pipeline::{LinkUpdate, PipelineSender, PipelineSendError};
use device::{DeviceState, StateMachine};
use errors::{ErrorDef, lookup};
use transport::{BluetoothTransport, TransportError, TransportEvent};

#[derive(Default)]
pub struct DeviceRuntime {
    transport: Option<Box<dyn BluetoothTransport>>,
    pipeline: Option<(u64, PipelineSender)>,
    pub link_connected: bool,
    pub link_name: String,
    /// v1.3 §1 `linkType`: `serial` / `ble` / `mock`, set by the caller that picks the transport
    /// (the transport itself only knows its display name). Never guessed by the frontend.
    pub link_type: &'static str,
    pub sm: StateMachine,
}

impl DeviceRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach and connect a transport. Callbacks feed the byte pipeline.
    pub fn connect(
        &mut self,
        mut transport: Box<dyn BluetoothTransport>,
        tx: PipelineSender,
    ) -> Result<(), TransportError> {
        // Tear down any live link first. Dropping a transport does not disconnect it: on a
        // single-connection BLE module (BT24) the peer still believes it is connected, so it
        // stops advertising and every later scan times out — the daemon then looks unable to
        // "find" a module that is physically fine. Concurrent connect attempts used to stack
        // exactly this way.
        if let Some(mut old) = self.transport.take() {
            old.disconnect();
        }
        self.link_connected = false;
        self.sm.on_link_lost();
        let data_tx = tx.clone();
        let epoch = tx.begin_link();
        self.pipeline = Some((epoch, tx.clone()));
        transport.on_data(Box::new(move |chunk| {
            data_tx.try_send_bytes(epoch, chunk).map_err(|error| match error {
                PipelineSendError::Full => TransportError::PortLost("字节管线积压已满，链路已中止以避免丢帧".into()),
                PipelineSendError::Closed => TransportError::PortLost("字节管线已关闭".into()),
                PipelineSendError::StaleConnection => TransportError::PortLost("链路代次已失效".into()),
            })
        }));
        let state_tx = tx;
        transport.on_state(Box::new(move |event| {
            state_tx.report_link(epoch, event);
        }));
        self.link_name = transport.name().to_string();
        if let Err(error) = transport.connect() {
            if let Some((_, sender)) = &self.pipeline {
                sender.report_link(epoch, TransportEvent::Error(error.clone()));
            }
            return Err(error);
        }
        self.link_connected = self.pipeline.as_ref().is_some_and(|(_, sender)| sender.is_epoch_open(epoch));
        self.transport = Some(transport);
        Ok(())
    }

    pub fn disconnect(&mut self) {
        if let Some((epoch, sender)) = &self.pipeline {
            sender.report_link(*epoch, TransportEvent::Disconnected);
        }
        if let Some(mut t) = self.transport.take() {
            t.disconnect();
        }
        self.link_connected = false;
        self.sm.on_link_lost();
    }

    pub fn write(&mut self, bytes: &[u8]) -> Result<(), TransportError> {
        if self.pipeline.as_ref().is_some_and(|(epoch, sender)| !sender.is_epoch_open(*epoch)) {
            return Err(TransportError::NotConnected);
        }
        match self.transport.as_mut() {
            Some(t) => t.write(bytes),
            None => Err(TransportError::NotConnected),
        }
    }

    /// Highest-priority write path for the `0x31` estop frame (contract §4 rule 3): SPP/BLE
    /// jump the queue of pending motion frames instead of waiting behind them.
    pub fn write_estop(&mut self, bytes: &[u8]) -> Result<(), TransportError> {
        if self.pipeline.as_ref().is_some_and(|(epoch, sender)| !sender.is_epoch_open(*epoch)) {
            return Err(TransportError::NotConnected);
        }
        match self.transport.as_mut() {
            Some(t) => t.send_estop(bytes),
            None => Err(TransportError::NotConnected),
        }
    }

    pub fn on_link_event(&mut self, event: &TransportEvent) {
        match event {
            TransportEvent::Connected => self.link_connected = true,
            TransportEvent::Disconnected | TransportEvent::Error(_) => {
                self.link_connected = false;
                self.sm.on_link_lost();
            }
        }
    }

    pub(crate) fn apply_pipeline_update(&mut self, update: &LinkUpdate, event: &TransportEvent) -> bool {
        if let Some((epoch, sender)) = &self.pipeline {
            if *epoch != update.epoch || !sender.is_current_update(update) {
                return false;
            }
        }
        self.on_link_event(event);
        true
    }

    pub(crate) fn fail_pipeline(&mut self, epoch: u64, error: TransportError) -> bool {
        let Some((current, sender)) = &self.pipeline else { return false };
        if *current != epoch {
            return false;
        }
        sender.report_link(epoch, TransportEvent::Error(error));
        self.disconnect();
        true
    }

    pub fn state(&self) -> DeviceState {
        self.sm.state()
    }

    pub fn attach_not_connected(&mut self, transport: Box<dyn BluetoothTransport>) {
        self.pipeline = None;
        self.link_name = transport.name().to_string();
        self.transport = Some(transport);
    }

    pub fn is_connected(&self) -> bool {
        self.link_connected && self.pipeline.as_ref().is_none_or(|(epoch, sender)| sender.is_epoch_open(*epoch))
    }
}

/// Structured link error for the WS/CLI layers.
pub fn link_error_info(code: u16) -> &'static ErrorDef {
    lookup(code).expect("link codes are in ERROR_TABLE")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::Metrics;
    use crate::pipeline::{PipelineCmd, PIPELINE_QUEUE_CAPACITY};
    use std::sync::Arc;
    use std::time::Duration;
    use transport::{BluetoothTransport, MockConfig, MockTransport};

    #[tokio::test]
    async fn mock_session_reaches_pipeline_through_trait_only() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("stream.bin");
        // One valid framed payload: "hi".
        std::fs::write(&file, framing::encode(b"hi").unwrap()).unwrap();

        let mut cfg = MockConfig::new(file);
        cfg.chunk_size = 3;
        cfg.chunk_delay = Duration::from_millis(1);
        let transport: Box<dyn BluetoothTransport> = Box::new(MockTransport::new(cfg));

        let (raw_tx, mut rx) = tokio::sync::mpsc::channel(PIPELINE_QUEUE_CAPACITY);
        let tx = PipelineSender::new(raw_tx, Arc::new(Metrics::default()));
        let mut rt = DeviceRuntime::new();
        rt.connect(transport, tx).unwrap();
        assert!(rt.is_connected());

        let mut got = Vec::new();
        while let Some(cmd) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.ok().flatten() {
            if let PipelineCmd::Bytes { bytes, .. } = cmd {
                got.extend_from_slice(&bytes.into_vec());
                if got.len() >= framing::encode(b"hi").unwrap().len() {
                    break;
                }
            }
        }
        assert_eq!(got, framing::encode(b"hi").unwrap(), "mock bytes must reach the pipeline unchanged");
        rt.disconnect();
        assert!(!rt.is_connected());
    }

    #[test]
    fn write_without_transport_is_rejected() {
        let mut rt = DeviceRuntime::new();
        assert_eq!(rt.write(b"x").unwrap_err().code(), errors::NOT_CONNECTED);
    }

    #[test]
    fn closed_pipeline_refuses_writes_before_the_link_event_is_consumed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("empty.bin");
        std::fs::write(&file, []).unwrap();
        let (raw_tx, _rx) = tokio::sync::mpsc::channel(1);
        let tx = PipelineSender::new(raw_tx, Arc::new(Metrics::default()));
        let mut rt = DeviceRuntime::new();
        rt.connect(Box::new(MockTransport::new(MockConfig::new(file))), tx.clone()).unwrap();
        let epoch = rt.pipeline.as_ref().unwrap().0;
        tx.report_link(epoch, TransportEvent::Error(TransportError::PortLost("test".into())));
        assert!(!rt.is_connected());
        assert_eq!(rt.write(b"x").unwrap_err().code(), errors::NOT_CONNECTED);
        assert_eq!(rt.write_estop(b"x").unwrap_err().code(), errors::NOT_CONNECTED);
        rt.disconnect();
    }

    #[test]
    fn old_link_update_cannot_disconnect_a_new_runtime_epoch() {
        let (raw_tx, _rx) = tokio::sync::mpsc::channel(1);
        let tx = PipelineSender::new(raw_tx, Arc::new(Metrics::default()));
        let updates = tx.subscribe_links();
        let old = tx.begin_link();
        tx.report_link(old, TransportEvent::Disconnected);
        let stale = updates.borrow().clone();
        let epoch = tx.begin_link();
        tx.report_link(epoch, TransportEvent::Connected);
        let mut rt = DeviceRuntime::new();
        rt.pipeline = Some((epoch, tx));
        rt.link_connected = true;
        assert!(!rt.apply_pipeline_update(&stale, &TransportEvent::Disconnected));
        assert!(rt.is_connected());
    }

}
