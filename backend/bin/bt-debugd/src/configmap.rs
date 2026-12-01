//! Sealed display tables (R14 envelope): state reason codes and telemetry channels.
//!
//! - `config/reason/<model>.json` — `{ "reasons": [{ "code": 4, "name": "电机过流 / 堵转" }] }`
//! - `config/telemetry/<model>.json` — `{ "channels": [{ "ch": 1, "name": "电机", "series": [
//!   { "index": 0, "id": "ch01.f0", "name": "目标位置", "unit": "°" } ] }] }`
//!
//! Both files use the same `_header` + crc32 envelope as parameter sets (`store::load_sealed`).
//! A missing or unreadable file is not fatal: the UI falls back to `原因码 0xNN` / `ch0xNN.fK`,
//! which is also the documented behaviour for unknown codes (appendix A v1.2 §5.2.1/§5.4.1).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// Motor channel: target/actual position+velocity+output; the host derives its PID error.
pub const TELEMETRY_CH_MOTOR: u8 = 0x01;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ReasonEntry {
    pub code: u8,
    pub name: String,
}

#[derive(Debug, Clone, Default)]
pub struct ReasonTable {
    entries: BTreeMap<u8, String>,
}

impl ReasonTable {
    /// Load `reason/<model>.json`, falling back to `reason/generic.json` (v1.3 §5.2.1: the
    /// generic table carries the new `0x08/0x10/0x11/0x12` codes that a v1.2 module table
    /// does not list), then to `0xNN` labels.
    pub fn load(config_dir: &Path, model: &str) -> Self {
        let path = config_dir.join("reason").join(format!("{model}.json"));
        let payload = match store::load_sealed(&path) {
            Ok((payload, _)) => payload,
            Err(_) => {
                let generic = config_dir.join("reason").join("generic.json");
                match store::load_sealed(&generic) {
                    Ok((payload, _)) => {
                        tracing::info!(target: "audit", path = %generic.display(), "reason table: generic fallback");
                        payload
                    }
                    Err(_) => {
                        tracing::info!(target: "audit", path = %path.display(), "reason table not loaded; using 0xNN labels");
                        return Self::default();
                    }
                }
            }
        };
        let entries = payload
            .get("reasons")
            .and_then(|v| v.as_array())
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| {
                        let code = row.get("code")?.as_u64()? as u8;
                        let name = row.get("name")?.as_str()?.to_string();
                        Some((code, name))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self { entries }
    }

    /// `0x00`–`0x7F` from the sealed table; unknown codes show `原因码 0xNN` (not an error).
    pub fn label(&self, code: u8) -> String {
        self.entries
            .get(&code)
            .cloned()
            .unwrap_or_else(|| format!("原因码 0x{code:02X}"))
    }

    pub fn entries(&self) -> Vec<ReasonEntry> {
        self.entries
            .iter()
            .map(|(code, name)| ReasonEntry { code: *code, name: name.clone() })
            .collect()
    }
}

/// Both display tables for one model, loaded once at startup.
#[derive(Debug, Clone, Default)]
pub struct Maps {
    pub reasons: ReasonTable,
    pub telemetry: TelemetryTable,
}

impl Maps {
    pub fn load(config_dir: &Path, model: &str) -> Self {
        Self {
            reasons: ReasonTable::load(config_dir, model),
            telemetry: TelemetryTable::load(config_dir, model),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SeriesDef {
    pub index: u8,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub unit: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ChannelDef {
    pub ch: u8,
    pub name: String,
    #[serde(default)]
    pub series: Vec<SeriesDef>,
    /// Host-derived series (PID error = target − actual); never on the wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<SeriesDef>,
}

#[derive(Debug, Clone, Default)]
pub struct TelemetryTable {
    channels: BTreeMap<u8, ChannelDef>,
}

impl TelemetryTable {
    pub fn load(config_dir: &Path, model: &str) -> Self {
        let path = config_dir.join("telemetry").join(format!("{model}.json"));
        let Ok((payload, _)) = store::load_sealed(&path) else {
            tracing::info!(target: "audit", path = %path.display(), "telemetry table not loaded; using generic channel ids");
            return Self::default();
        };
        let channels = payload
            .get("channels")
            .and_then(|v| v.as_array())
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| serde_json::from_value::<ChannelDef>(row.clone()).ok())
                    .map(|c| (c.ch, c))
                    .collect()
            })
            .unwrap_or_default();
        Self { channels }
    }

    /// Stable chart id: the table's `id`, else `ch01.f3` (unknown ch ⇒ `ch0x09.f0`).
    pub fn sample_id(&self, ch: u8, index: usize) -> String {
        if let Some(channel) = self.channels.get(&ch) {
            if let Some(series) = channel.series.iter().find(|s| s.index as usize == index) {
                return series.id.clone();
            }
        }
        // Channels 1–3 are protocol-defined (decisions T3 §4) even when the sealed table is
        // missing: keep their decimal naming `ch01.f5`. Anything else is `ch0xNN.fK` (§9 rule 3).
        if self.channels.contains_key(&ch) || matches!(ch, 1..=3) {
            if ch < 10 {
                format!("ch0{ch}.f{index}")
            } else {
                format!("ch{ch}.f{index}")
            }
        } else {
            format!("ch0x{ch:02X}.f{index}")
        }
    }

    /// Display name for a sample id (`ch01.err` is the host-computed PID error).
    pub fn sample_name(&self, id: &str) -> String {
        for channel in self.channels.values() {
            for series in channel.series.iter().chain(channel.error.iter()) {
                if series.id == id {
                    return series.name.clone();
                }
            }
        }
        if let Some(ch) = id.strip_prefix("ch").and_then(|rest| rest.split('.').next()) {
            if let Ok(code) = u8::from_str_radix(ch, 16) {
                if let Some(channel) = self.channels.get(&code) {
                    return format!("{}.{}", channel.name, id.rsplit('.').next().unwrap_or(""));
                }
            }
        }
        id.to_string()
    }

    /// `ch01.err` for the motor channel's target − actual error (host-computed, not on the wire).
    pub fn error_id(&self, ch: u8) -> String {
        self.channels
            .get(&ch)
            .and_then(|c| c.error.as_ref())
            .map(|s| s.id.clone())
            .unwrap_or_else(|| {
                if ch < 10 {
                    format!("ch0{ch}.err")
                } else {
                    format!("ch0x{ch:02X}.err")
                }
            })
    }

    pub fn error_name(&self, ch: u8) -> String {
        self.channels
            .get(&ch)
            .and_then(|c| c.error.as_ref())
            .map(|s| s.name.clone())
            .unwrap_or_else(|| {
                let channel = self
                    .channels
                    .get(&ch)
                    .map(|c| c.name.clone())
                    .unwrap_or_else(|| format!("ch{ch}"));
                format!("{channel}.误差")
            })
    }

    pub fn channels(&self) -> Vec<ChannelDef> {
        self.channels.values().cloned().collect()
    }

    /// Serialisable form for the WS `hello` event.
    pub fn meta(&self) -> Vec<ChannelDef> {
        self.channels()
    }
}
