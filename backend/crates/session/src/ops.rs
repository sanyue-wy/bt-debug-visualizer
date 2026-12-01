//! Download orchestration: HELLO, single write + readback, group download with partial effect,
//! full readback, report rate, calibration and flash save (R12, R25, R33; AC-13–AC-16, AC-19,
//! AC-25, AC-26, AC-41, AC-42, AC-44).
//!
//! The partial-effect rules (appendix A §4, AGENT_PROMPT §3.7):
//! - a host write changes the device RAM value only when the device answers `Accepted`;
//! - the local value follows the **readback**, never the request;
//! - timeout / reject / link loss leave both sides unchanged and are recorded as "未生效";
//! - a group stops at the first failure (the earlier items stay effective) and never re-sends
//!   the items that already succeeded;
//! - only a fully applied group whose readback matches bumps the parameter-set version.

use crate::assoc::{Client, ClientError, RequestClass};
use crate::paramset::{ChangeEntry, ChangeResult, ParamSet};
use device::DeviceState;
use gate::Gate;
use pdef::{Access, DType, ModelTable, ParamMeta};
use protocol::{
    encode_get, encode_list_request, encode_pset_version, encode_report_rate, encode_set,
    encode_zero_calib, parse_get_response, parse_list_response, parse_report_rate,
    parse_set_response, Frame, HelloInfo, ParamId, ResultCode, Value, ValueType, CMD_GET, CMD_HELLO,
    CMD_LIST, CMD_PSET_VERSION, CMD_REPORT_RATE, CMD_SAVE, CMD_SET, CMD_ZERO_CALIB,
};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

/// Frozen protocol version, encoded as major.minor (`0x0100` = v1.0, appendix A v1.2 §5.1).
pub const SUPPORTED_PROTO_VER: u16 = 0x0100;
/// HELLO `proto_ver` at or above this means the firmware de-duplicates actions by (cmd, seq).
pub const PROTO_ACTION_DEDUP: u16 = 0x0100;
/// AC-14 / R25: at most 16 parameters per group download.
pub const MAX_BATCH: usize = 16;
/// Servo debug module: fixed angle slots `SERVO1_ANGLE` … `SERVO8_ANGLE` in the pdef.
pub const MAX_SERVOS: u8 = 8;

/// Parameter ID for a 1-based servo slot. The range is the UI/protocol contract; the pdef and
/// firmware decide which slots actually exist.
pub fn servo_param_id(index: u8) -> Option<String> {
    (1..=MAX_SERVOS).contains(&index).then(|| format!("SERVO{index}_ANGLE"))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, thiserror::Error)]
#[error("{code}: {message}")]
pub struct OpsError {
    pub code: u16,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub param_id: Option<String>,
}

impl OpsError {
    pub fn new(code: u16, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), param_id: None }
    }

    pub fn param(code: u16, id: &str, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), param_id: Some(id.to_string()) }
    }
}

fn client_error(e: ClientError) -> OpsError {
    OpsError::new(e.error_code().unwrap_or(0), e.to_string())
}

fn protocol_error(e: protocol::ProtocolError) -> OpsError {
    OpsError::new(e.code(), e.to_string())
}

/// Failure modes of the single-item LIST sweep (appendix A v1.2 §7).
enum SweepError {
    Client(ClientError),
    /// The firmware does not implement the v1.2 LIST layout (first request rejected).
    Unsupported,
    Rejected(u16, ResultCode),
    Format,
    /// `total` changed between two replies of the same sweep.
    TotalChanged,
    IndexMismatch(u16),
}

impl SweepError {
    fn into_ops(self) -> OpsError {
        match self {
            SweepError::Client(e) => client_error(e),
            SweepError::Unsupported => OpsError::new(errors::UNSUPPORTED_PARAM, "设备不支持 LIST"),
            SweepError::Rejected(index, result) => OpsError::new(
                crate::assoc::result_error_code(result).unwrap_or(errors::ILLEGAL_VALUE),
                format!("LIST 第 {index} 项被拒绝（result {}）", result.byte()),
            ),
            SweepError::Format => OpsError::new(errors::L2_FRAME_FORMAT, "LIST 应答格式错误"),
            SweepError::TotalChanged => {
                OpsError::new(errors::L2_FRAME_FORMAT, "LIST total 不一致，重试后仍失败")
            }
            SweepError::IndexMismatch(index) => OpsError::new(
                errors::L2_FRAME_FORMAT,
                format!("LIST 第 {index} 项 index 与请求不一致"),
            ),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteOutcome {
    pub param_id: String,
    pub requested: f64,
    pub previous: Option<f64>,
    /// Value now believed to be on the device (readback when available).
    pub device_value: Option<f64>,
    pub readback: Option<f64>,
    pub readback_ok: bool,
    pub result: ChangeResult,
    pub code: Option<u16>,
    pub message: String,
    pub elapsed_ms: u64,
}

impl WriteOutcome {
    fn ok(&self) -> bool {
        self.result == ChangeResult::Applied && self.readback_ok
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchOutcome {
    pub group: Option<String>,
    pub items: Vec<WriteOutcome>,
    pub applied: usize,
    pub failed: usize,
    pub partial: bool,
    pub stopped_at: Option<String>,
    pub version_bumped: bool,
    pub pset_version: u32,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServoOutcome {
    pub servos: Vec<WriteOutcome>,
    pub applied: usize,
    pub failed: usize,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadOutcome {
    pub values: BTreeMap<String, f64>,
    /// Parameters flagged "非法" upstream (2001); their raw value is still present.
    pub illegal: Vec<String>,
    pub source: &'static str,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HelloReport {
    pub proto_ver: u16,
    pub state: DeviceState,
    pub uid: String,
    pub uid_valid: bool,
    pub fw_ver: u16,
    pub pset_ver: u32,
    pub rate: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CalibReply {
    /// Device finished immediately.
    Done,
    /// Device answered `6 进行中`; the completion arrives as a 0x43 push (≤10 s).
    InProgress,
}

pub struct Session {
    pub client: Arc<Client>,
    pub table: ModelTable,
    pub gate: Option<Arc<Gate>>,
    pub state: DeviceState,
    /// Last known device RAM values (from GET/LIST/SET readback).
    pub values: BTreeMap<String, f64>,
    pub illegal: HashSet<String>,
    pub hello: Option<HelloReport>,
    pub pset: Option<ParamSet>,
    /// Parameter-set version reported by the device in HELLO (0 = none).
    pub device_pset_ver: u32,
    pub report_hz: u8,
}

impl Session {
    pub fn new(client: Arc<Client>, table: ModelTable, gate: Option<Arc<Gate>>) -> Self {
        Self {
            client,
            table,
            gate,
            state: DeviceState::Disconnected,
            values: BTreeMap::new(),
            illegal: HashSet::new(),
            hello: None,
            pset: None,
            device_pset_ver: 0,
            report_hz: 50,
        }
    }

    pub fn param(&self, id: &str) -> Result<&ParamMeta, OpsError> {
        self.table
            .params
            .iter()
            .find(|p| p.id == id)
            .ok_or_else(|| OpsError::param(errors::UNSUPPORTED_PARAM, id, format!("参数 {id} 不在参数表中")))
    }

    /// Build the value map used by gate `compare` rules.
    fn gate_values(&self) -> HashMap<String, f64> {
        self.values.iter().map(|(k, v)| (k.clone(), *v)).collect()
    }

    fn check_write(&self, id: &str, value: f64, wire: Option<ValueType>) -> Result<&ParamMeta, OpsError> {
        let req = validate::WriteRequest {
            param_id: id,
            value,
            wire_type: wire,
            state: self.state,
            current: self.values.get(id).copied(),
            values: &self.gate_values(),
        };
        validate::check_write(&self.table, self.gate.as_deref(), &req).map_err(|v| OpsError {
            code: v.code,
            message: v.message,
            param_id: Some(v.param_id),
        })
    }

    fn check_upstream(&mut self, id: &str, value: f64) {
        let values = self.gate_values();
        let check = validate::check_upstream(
            &self.table,
            self.gate.as_deref(),
            id,
            value,
            self.state,
            &values,
        );
        if check.illegal {
            self.illegal.insert(id.to_string());
            if let Some(v) = check.marker() {
                tracing::warn!(
                    target: "audit",
                    code = v.code,
                    param = id,
                    value,
                    "upstream value marked illegal and passed through: {}",
                    v.message
                );
            }
        } else {
            self.illegal.remove(id);
        }
    }

    /// HELLO handshake and identity/version bookkeeping.
    pub async fn hello<F>(&mut self, send: &mut F) -> Result<HelloReport, OpsError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        let frame = self
            .client
            .call(CMD_HELLO, Vec::new(), RequestClass::Read, &mut *send)
            .await
            .map_err(client_error)?;
        if let Some(code) = crate::assoc::result_error_code(frame.result.unwrap_or(ResultCode::Busy)) {
            return Err(OpsError::new(code, format!("HELLO 被拒绝（result {:?}）", frame.result)));
        }
        let info = HelloInfo::decode(&frame).map_err(|e| OpsError::new(e.code(), format!("HELLO 格式错误: {e}")))?;
        if info.proto_ver > SUPPORTED_PROTO_VER {
            return Err(OpsError::new(
                errors::PROTOCOL_VERSION_MISMATCH,
                format!("协议版本不匹配：设备 {:#06x}，上位机最高支持 {SUPPORTED_PROTO_VER:#06x}", info.proto_ver),
            ));
        }
        // Plan A vs plan B is decided by proto_ver only (never fw_ver): appendix A v1.2 §6.
        let dedup = info.proto_ver >= PROTO_ACTION_DEDUP;
        self.client.set_action_dedup(dedup);
        if !dedup {
            tracing::warn!(
                target: "audit",
                proto_ver = format_args!("{:#06x}", info.proto_ver),
                "firmware does not de-duplicate actions; actions will not be retried (plan B)"
            );
        }
        let (state, err) = DeviceState::from_report(info.state);
        if let Some(e) = err {
            tracing::error!(
                target: "audit",
                code = e.code,
                "undefined device state {} treated as fault (2006)",
                info.state
            );
        }
        let uid = protocol::uid_hex(&info.uid);
        let uid_valid = protocol::uid_is_valid(&info.uid);
        self.state = state;
        self.device_pset_ver = info.pset_ver;
        self.report_hz = info.rate;
        let report = HelloReport {
            proto_ver: info.proto_ver,
            state,
            uid,
            uid_valid,
            fw_ver: info.fw_ver,
            pset_ver: info.pset_ver,
            rate: info.rate,
        };
        self.hello = Some(report.clone());
        Ok(report)
    }

    fn decode_value(&mut self, id: &str, value: Value) -> f64 {
        let raw = value.as_f64();
        self.values.insert(id.to_string(), raw);
        self.check_upstream(id, raw);
        raw
    }

    /// GET one parameter.
    pub async fn read_param<F>(&mut self, id: &str, send: &mut F) -> Result<f64, OpsError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        let pid = ParamId::new(id).map_err(protocol_error)?;
        let frame = self
            .client
            .call(CMD_GET, encode_get(&pid), RequestClass::Read, &mut *send)
            .await
            .map_err(client_error)?;
        let (rid, value) = self.expect_value(frame, id)?;
        Ok(self.decode_value(rid.as_str(), value))
    }

    fn expect_value(&self, frame: Frame, id: &str) -> Result<(ParamId, Value), OpsError> {
        if let Some(result) = frame.result {
            if result != ResultCode::Accepted {
                let code = crate::assoc::result_error_code(result).unwrap_or(errors::ILLEGAL_VALUE);
                return Err(OpsError::param(code, id, format!("设备拒绝：result {}", result.byte())));
            }
        }
        parse_get_response(&frame.payload).map_err(|e| OpsError::param(e.code(), id, e.to_string()))
    }

    /// Read the whole set by sweeping LIST index 0..total-1 (one item per request, appendix A
    /// v1.2 §7). A firmware that rejects the first LIST request falls back to per-parameter GET;
    /// an inconsistent `total` restarts the sweep once and then fails with 1007.
    pub async fn read_all<F>(&mut self, send: &mut F) -> Result<ReadOutcome, OpsError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        let started = Instant::now();
        let mut source = "list";
        let mut seen: HashSet<String> = HashSet::new();
        let mut list_used = false;
        for attempt in 0..2u8 {
            match self.list_sweep(send).await {
                Ok(ids) => {
                    seen = ids;
                    list_used = true;
                    break;
                }
                Err(SweepError::Unsupported) => {
                    tracing::info!(
                        target: "audit",
                        "LIST not supported by firmware; falling back to GET"
                    );
                    break;
                }
                Err(SweepError::Client(ClientError::LinkDown)) => {
                    return Err(client_error(ClientError::LinkDown));
                }
                Err(SweepError::Client(e)) => {
                    tracing::info!(target: "audit", "LIST failed ({}); falling back to GET", e);
                    break;
                }
                Err(SweepError::TotalChanged) if attempt == 0 => {
                    tracing::warn!(
                        target: "audit",
                        "LIST total changed during the sweep; restarting once from index 0"
                    );
                    continue;
                }
                Err(e) => return Err(e.into_ops()),
            }
        }
        if !list_used {
            source = "get";
            self.read_all_by_get(send).await?;
            seen.extend(self.table.params.iter().map(|p| p.id.clone()));
        }
        // Any table row missing from the LIST answer is fetched individually so readback diffs
        // never treat unknown values as "only local" (degraded path, `list+get`).
        let missing: Vec<String> = self
            .table
            .params
            .iter()
            .filter(|p| !seen.contains(&p.id))
            .map(|p| p.id.clone())
            .collect();
        if !missing.is_empty() {
            source = if seen.is_empty() { "get" } else { "list+get" };
            for id in missing {
                match self.read_param(&id, send).await {
                    Ok(_) => {}
                    Err(e) if e.code == errors::UNSUPPORTED_PARAM => {
                        tracing::info!(target: "audit", param = %id, "firmware does not implement this table row; skipped");
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(ReadOutcome {
            values: self.values.clone(),
            illegal: self.illegal.iter().cloned().collect(),
            source,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// LIST sweep: index 0 gives `total`; every further item is requested serially. A reply whose
    /// index does not match the request is discarded and re-requested (treated as a timeout).
    async fn list_sweep<F>(&mut self, send: &mut F) -> Result<HashSet<String>, SweepError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        let mut seen = HashSet::new();
        let mut total: Option<u16> = None;
        let mut index: u16 = 0;
        let mut mismatches = 0u8;
        loop {
            let frame = self
                .client
                .call(CMD_LIST, encode_list_request(index), RequestClass::Read, &mut *send)
                .await
                .map_err(SweepError::Client)?;
            let result = frame.result.unwrap_or(ResultCode::Busy);
            if result != ResultCode::Accepted {
                if total.is_none() {
                    return Err(SweepError::Unsupported);
                }
                return Err(SweepError::Rejected(index, result));
            }
            let item = parse_list_response(&frame.payload).map_err(|_| SweepError::Format)?;
            match total {
                Some(t) if item.total != t => return Err(SweepError::TotalChanged),
                Some(_) => {}
                None => {
                    total = Some(item.total);
                    if item.total == 0 {
                        return Ok(seen);
                    }
                }
            }
            if item.index != index {
                mismatches += 1;
                if mismatches >= 2 {
                    return Err(SweepError::IndexMismatch(index));
                }
                tracing::debug!(
                    target: "audit",
                    requested = index,
                    answered = item.index,
                    "LIST index mismatch; discarding the reply and re-requesting"
                );
                continue;
            }
            seen.insert(item.id.as_str().to_string());
            self.decode_value(item.id.as_str(), item.value);
            if index + 1 >= total.unwrap() {
                return Ok(seen);
            }
            index += 1;
            mismatches = 0;
        }
    }

    async fn read_all_by_get<F>(&mut self, send: &mut F) -> Result<(), OpsError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        let ids: Vec<String> = self.table.params.iter().map(|p| p.id.clone()).collect();
        for id in ids {
            match self.read_param(&id, send).await {
                Ok(_) => {}
                // A host table may list optional/overlay rows a given firmware does not implement
                // (e.g. servo slots that are not wired). That must not abort the full read.
                Err(e) if e.code == errors::UNSUPPORTED_PARAM => {
                    tracing::info!(target: "audit", param = %id, "firmware does not implement this table row; skipped");
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Single write: validate → SET → readback → record. Local value follows the readback.
    pub async fn write_param<F1, F2>(
        &mut self,
        id: &str,
        value: f64,
        send: &mut F1,
        read_send: &mut F2,
    ) -> Result<WriteOutcome, OpsError>
    where
        F1: FnMut(&[u8]) -> Result<(), String>,
        F2: FnMut(&[u8]) -> Result<(), String>,
    {
        let started = Instant::now();
        let meta = self.check_write(id, value, None)?.clone();
        let wire = crate::paramset::wire_type_for(meta.dtype)
            .ok_or_else(|| OpsError::param(errors::ILLEGAL_VALUE, id, "该数据类型无法通过 L2 下发"))?;
        let encoded = Value::from_f64_for_type(wire, value)
            .map_err(|e| OpsError::param(errors::ILLEGAL_VALUE, id, e.to_string()))?;
        let pid = ParamId::new(id).map_err(protocol_error)?;
        let previous = self.pset.as_ref().and_then(|p| p.value(id)).or_else(|| self.values.get(id).copied());

        let response = self
            .client
            .call(CMD_SET, encode_set(&pid, encoded), RequestClass::Write, &mut *send)
            .await;

        let mut outcome = match response {
            Ok(frame) => match frame.result.unwrap_or(ResultCode::Busy) {
                ResultCode::Accepted => {
                    let readback = self.read_param(id, read_send).await.ok();
                    let readback_ok = readback.map(|r| same_value(meta.dtype, value, r)).unwrap_or(false);
                    WriteOutcome {
                        param_id: id.to_string(),
                        requested: value,
                        previous,
                        device_value: readback.or_else(|| self.values.get(id).copied()),
                        readback,
                        readback_ok,
                        result: if readback_ok { ChangeResult::Applied } else { ChangeResult::ReadbackMismatch },
                        code: None,
                        message: if readback_ok {
                            "已下发并回读一致".into()
                        } else {
                            "设备已接受，但回读与请求不一致（以设备值为准）".into()
                        },
                        elapsed_ms: started.elapsed().as_millis() as u64,
                    }
                }
                other => {
                    let code = other.error_code();
                    WriteOutcome {
                        param_id: id.to_string(),
                        requested: value,
                        previous,
                        device_value: self.values.get(id).copied(),
                        readback: None,
                        readback_ok: false,
                        result: ChangeResult::Rejected,
                        code,
                        message: format!("设备拒绝：result {}（{}）", other.byte(), other.label()),
                        elapsed_ms: started.elapsed().as_millis() as u64,
                    }
                }
            },
            Err(e) => WriteOutcome {
                param_id: id.to_string(),
                requested: value,
                previous,
                device_value: self.values.get(id).copied(),
                readback: None,
                readback_ok: false,
                result: ChangeResult::Timeout,
                code: e.error_code(),
                message: e.to_string(),
                elapsed_ms: started.elapsed().as_millis() as u64,
            },
        };
        outcome.elapsed_ms = started.elapsed().as_millis() as u64;

        // Local parameter set follows the device: only a matching readback updates it.
        if outcome.readback_ok {
            if let Some(pset) = self.pset.as_mut() {
                pset.set_value(&meta, outcome.readback.unwrap_or(value), now_ms());
            }
        }
        if outcome.result != ChangeResult::Applied || !outcome.readback_ok {
            tracing::warn!(
                target: "audit",
                code = outcome.code,
                param = id,
                requested = value,
                readback = outcome.readback,
                "write not applied"
            );
        }
        if let Some(pset) = self.pset.as_mut() {
            pset.record(ChangeEntry {
                at_ms: now_ms(),
                param_id: id.to_string(),
                old_value: previous,
                new_value: value,
                result: outcome.result.clone(),
                code: outcome.code,
                batch: None,
            });
        }
        Ok(outcome)
    }

    /// Group download (AC-14, R25): ≤16 items, stop at the first failure, never resend the
    /// successful prefix; bump the version only when everything applied and read back equal.
    pub async fn write_group<F1, F2>(
        &mut self,
        group: &str,
        values: &BTreeMap<String, f64>,
        send: &mut F1,
        read_send: &mut F2,
    ) -> Result<BatchOutcome, OpsError>
    where
        F1: FnMut(&[u8]) -> Result<(), String>,
        F2: FnMut(&[u8]) -> Result<(), String>,
    {
        if values.len() > MAX_BATCH {
            return Err(OpsError::new(
                errors::DOWNSTREAM_OUT_OF_RANGE,
                format!("一次最多下发 {MAX_BATCH} 项，当前 {} 项", values.len()),
            ));
        }
        if values.len() > 1 {
            if let Some(pset) = self.pset.as_ref() {
                if !pset.may_download_group(self.device_pset_ver) {
                    return Err(OpsError::new(
                        errors::STATE_NOT_ALLOWED,
                        format!(
                            "设备参数集版本 {} 与本地版本 {} 不一致，请先处理回读差异（AC-12）",
                            self.device_pset_ver, pset.pset_version
                        ),
                    ));
                }
            }
        }
        let started = Instant::now();
        let ordered = self.table_order(values);
        let mut items = Vec::new();
        let mut stopped_at = None;
        for (id, value) in &ordered {
            let outcome = self.write_param(id, *value, send, read_send).await?;
            let ok = outcome.ok();
            items.push(outcome);
            if !ok {
                stopped_at = Some(id.clone());
                break;
            }
        }
        let all_ok = stopped_at.is_none();
        let applied = items.iter().filter(|i| i.ok()).count();
        let failed = items.len() - applied;

        let mut version_bumped = false;
        let mut pset_version = self.pset.as_ref().map(|p| p.pset_version).unwrap_or(0);
        if all_ok && !items.is_empty() && self.pset.is_some() {
            // Rule: bump, then write 0x21. If the device does not take the new version, keep
            // both sides on the old one so rule 6 (version equality) still holds.
            let candidate = pset_version.saturating_add(1);
            let frame = self
                .client
                .call(CMD_PSET_VERSION, encode_pset_version(candidate), RequestClass::Write, &mut *send)
                .await;
            match frame {
                Ok(f) if f.result == Some(ResultCode::Accepted) => {
                    if let Some(pset) = self.pset.as_mut() {
                        pset.pset_version = candidate;
                        pset.updated_at_ms = now_ms();
                    }
                    self.device_pset_ver = candidate;
                    pset_version = candidate;
                    version_bumped = true;
                }
                Ok(f) => {
                    tracing::warn!(
                        target: "audit",
                        result = f.result.map(|r| r.byte()),
                        "parameter-set version write rejected; version kept"
                    );
                }
                Err(e) => {
                    tracing::warn!(target: "audit", "parameter-set version write failed: {e}; version kept");
                }
            }
        }
        let partial = !items.is_empty() && !all_ok;
        if let Some(pset) = self.pset.as_mut() {
            for item in &items {
                if let Some(last) = pset.change_log.last_mut() {
                    if last.param_id == item.param_id && last.batch.is_none() {
                        last.batch = Some(format!("group:{group}"));
                    }
                }
            }
        }
        Ok(BatchOutcome {
            group: Some(group.to_string()),
            applied,
            failed,
            partial,
            stopped_at,
            version_bumped,
            pset_version,
            items,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// Servo debug batch (≤ [`MAX_SERVOS`]): write each `SERVOn_ANGLE` in index order and keep
    /// going after a rejection so the operator sees every slot's result. Angles are action-style
    /// RAM values, so the parameter-set version is deliberately **not** bumped.
    pub async fn write_servos<F1, F2>(
        &mut self,
        angles: &[(u8, f64)],
        send: &mut F1,
        read_send: &mut F2,
    ) -> Result<ServoOutcome, OpsError>
    where
        F1: FnMut(&[u8]) -> Result<(), String>,
        F2: FnMut(&[u8]) -> Result<(), String>,
    {
        if angles.is_empty() {
            return Err(OpsError::new(errors::ILLEGAL_VALUE, "至少选择一个舵机"));
        }
        if angles.len() > MAX_SERVOS as usize {
            return Err(OpsError::new(
                errors::ILLEGAL_VALUE,
                format!("一次最多下发 {MAX_SERVOS} 个舵机，当前 {} 个", angles.len()),
            ));
        }
        // Validate the whole batch before touching the wire: a bad index or out-of-range angle
        // must not leave the earlier servos moved.
        let mut seen = HashSet::new();
        for (index, angle) in angles {
            let id = servo_param_id(*index).ok_or_else(|| {
                OpsError::new(errors::ILLEGAL_VALUE, format!("舵机编号 {index} 超出 1–{MAX_SERVOS}"))
            })?;
            if !seen.insert(*index) {
                return Err(OpsError::new(errors::ILLEGAL_VALUE, format!("舵机 {index} 重复")));
            }
            if !angle.is_finite() {
                return Err(OpsError::param(errors::ILLEGAL_VALUE, &id, "角度必须是有限数值"));
            }
            self.check_write(&id, *angle, None)?;
        }

        let started = Instant::now();
        let mut servos = Vec::with_capacity(angles.len());
        for (index, angle) in angles {
            let id = servo_param_id(*index).expect("validated above");
            servos.push(self.write_param(&id, *angle, send, read_send).await?);
        }
        let applied = servos.iter().filter(|o| o.ok()).count();
        let failed = servos.len() - applied;
        Ok(ServoOutcome {
            servos,
            applied,
            failed,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// Apply selected readback-diff rows (AC-12).
    pub async fn apply_diff<F1, F2>(
        &mut self,
        values: &BTreeMap<String, f64>,
        send: &mut F1,
        read_send: &mut F2,
    ) -> Result<BatchOutcome, OpsError>
    where
        F1: FnMut(&[u8]) -> Result<(), String>,
        F2: FnMut(&[u8]) -> Result<(), String>,
    {
        self.write_group("diff", values, send, read_send).await
    }

    /// Report rate (R33, AC-44): 1–100 Hz, the response echoes the effective value.
    pub async fn set_report_rate<F>(&mut self, hz: u8, send: &mut F) -> Result<u8, OpsError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        if !(1..=100).contains(&hz) {
            return Err(OpsError::new(errors::DOWNSTREAM_OUT_OF_RANGE, format!("上报频率 {hz} Hz 超出 1–100")));
        }
        if !validate::read_allowed(self.state) {
            return Err(OpsError::new(errors::STATE_NOT_ALLOWED, "当前状态不允许修改上报频率"));
        }
        let frame = self
            .client
            .call(CMD_REPORT_RATE, encode_report_rate(hz), RequestClass::Write, &mut *send)
            .await
            .map_err(client_error)?;
        if frame.result != Some(ResultCode::Accepted) {
            let code = frame.result.and_then(|r| r.error_code()).unwrap_or(errors::ILLEGAL_VALUE);
            return Err(OpsError::new(code, format!("设备拒绝上报频率：result {:?}", frame.result)));
        }
        let actual = parse_report_rate(&frame.payload).map_err(protocol_error)?;
        self.report_hz = actual;
        Ok(actual)
    }

    /// Calibration (action class: no automatic retry unless the firmware de-dups by seq).
    pub async fn zero_calib<F>(&mut self, mask: u8, send: &mut F) -> Result<CalibReply, OpsError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        if mask == 0 || mask & !0x07 != 0 {
            return Err(OpsError::new(errors::ILLEGAL_VALUE, format!("校准掩码 {mask:#04x} 非法（bit0..2）")));
        }
        let permitted = device::permissions(self.state);
        if !permitted.write {
            return Err(OpsError::new(errors::STATE_NOT_ALLOWED, "当前状态不允许零偏校准"));
        }
        let frame = self
            .client
            .call(CMD_ZERO_CALIB, encode_zero_calib(mask), RequestClass::Action, &mut *send)
            .await
            .map_err(client_error)?;
        match frame.result.unwrap_or(ResultCode::Busy) {
            ResultCode::Accepted => Ok(CalibReply::Done),
            ResultCode::InProgress => Ok(CalibReply::InProgress),
            other => Err(OpsError::new(
                other.error_code().unwrap_or(errors::ILLEGAL_VALUE),
                format!("设备拒绝校准：result {}", other.byte()),
            )),
        }
    }

    /// Save persistable parameters to device Flash (action class).
    pub async fn save_flash<F>(&mut self, send: &mut F) -> Result<(), OpsError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        let frame = self
            .client
            .call(CMD_SAVE, Vec::new(), RequestClass::Action, &mut *send)
            .await
            .map_err(client_error)?;
        match frame.result.unwrap_or(ResultCode::Busy) {
            ResultCode::Accepted => Ok(()),
            other => Err(OpsError::new(
                other.error_code().unwrap_or(errors::ILLEGAL_VALUE),
                format!("保存到 Flash 失败：result {}", other.byte()),
            )),
        }
    }

    /// Write the parameter-set version directly (used when creating a set on a fresh device).
    pub async fn write_pset_version<F>(&mut self, version: u32, send: &mut F) -> Result<(), OpsError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        let frame = self
            .client
            .call(CMD_PSET_VERSION, encode_pset_version(version), RequestClass::Write, &mut *send)
            .await
            .map_err(client_error)?;
        if frame.result != Some(ResultCode::Accepted) {
            let code = frame.result.and_then(|r| r.error_code()).unwrap_or(errors::ILLEGAL_VALUE);
            return Err(OpsError::new(code, format!("写参数集版本被拒绝：result {:?}", frame.result)));
        }
        self.device_pset_ver = version;
        if let Some(pset) = self.pset.as_mut() {
            pset.pset_version = version;
            pset.updated_at_ms = now_ms();
        }
        Ok(())
    }

    /// Parse a SET response echo (golden frame) when a caller needs the exact device value.
    pub fn parse_set_echo(frame: &Frame) -> Result<(ParamId, Value), protocol::ProtocolError> {
        parse_set_response(frame)
    }

    /// Order a batch by the table's declaration order (unknown ids last, alphabetically).
    fn table_order(&self, values: &BTreeMap<String, f64>) -> Vec<(String, f64)> {
        let mut out = Vec::with_capacity(values.len());
        for p in &self.table.params {
            if let Some(v) = values.get(&p.id) {
                out.push((p.id.clone(), *v));
            }
        }
        for (id, v) in values {
            if !self.table.params.iter().any(|p| &p.id == id) {
                out.push((id.clone(), *v));
            }
        }
        out
    }

    /// Snapshot for the UI.
    pub fn values_snapshot(&self) -> BTreeMap<String, f64> {
        self.values.clone()
    }

    /// The table's group names in declaration order.
    pub fn groups(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for p in &self.table.params {
            if seen.insert(p.group.clone()) {
                out.push(p.group.clone());
            }
        }
        out
    }

    /// IDs of one group, capped at [`MAX_BATCH`].
    pub fn group_ids(&self, group: &str) -> Vec<String> {
        self.table
            .params
            .iter()
            .filter(|p| p.group == group && p.access == Access::Rw)
            .take(MAX_BATCH)
            .map(|p| p.id.clone())
            .collect()
    }
}

/// Compare at the wire resolution: float32 is compared after rounding.
pub fn same_value(dtype: DType, requested: f64, readback: f64) -> bool {
    match dtype {
        DType::Float32 => (requested as f32) == (readback as f32),
        _ => requested == readback,
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
#[path = "ops_tests.rs"]
mod tests;
