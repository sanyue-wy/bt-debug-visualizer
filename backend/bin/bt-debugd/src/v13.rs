//! v1.3 view builders: the **only** place where the frozen WS JSON shapes of
//! `docs/ws_v13_contract.md` are produced (§2 `ActionView`, §3 `ProfileView` / `telemetry_meta`).
//!
//! Two rules live here and nowhere else:
//!
//! * **camelCase on the wire.** `pdef::ActiveProfile` is a *file* format and keeps `snake_case`
//!   (its own `serde` derive is what `bt-debugd seal` writes and what `load_checked` reads).
//!   The contract promises the WS `ProfileView` in camelCase, so the conversion happens here, on
//!   the way out — never by changing the file schema.
//! * **Profile telemetry beats the module table** (contract §4 rule 7): [`telemetry_meta`] only
//!   falls back to `config/telemetry/<蓝牙型号>.json` when the active profile declares no
//!   channels, which is exactly the v1.2 / unknown-model case.

use crate::configmap::Maps;
use pdef::ActiveProfile;
use serde_json::{json, Map, Value as Json};
use session::{ActionOutcome, TuneStatus};

/// Recursively rename every object key from `snake_case` to `camelCase`.
///
/// Arrays keep their order (the contract's field order *is* the wire order), and non-string
/// scalars are passed through untouched.
pub fn camelize(value: Json) -> Json {
    match value {
        Json::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (key, value) in map {
                out.insert(camel_key(&key), camelize(value));
            }
            Json::Object(out)
        }
        Json::Array(items) => Json::Array(items.into_iter().map(camelize).collect()),
        other => other,
    }
}

/// `telemetry_channels` → `telemetryChannels`, `telem_motion_threshold` → `telemMotionThreshold`.
/// Already-camel keys (`rateDivisor`) are left alone, so a `#[serde(rename_all = "camelCase")]`
/// type nested inside a profile round-trips unchanged.
fn camel_key(key: &str) -> String {
    if !key.contains('_') {
        return key.to_string();
    }
    let mut out = String::with_capacity(key.len());
    let mut upper = false;
    for ch in key.chars() {
        match ch {
            '_' => upper = true,
            c if upper => {
                out.extend(c.to_uppercase());
                upper = false;
            }
            c => out.push(c),
        }
    }
    out
}

/// The active profile as the frontend sees it (`profile.get`, the `profile` event, `hello`).
pub fn profile_view(profile: &ActiveProfile) -> Json {
    match serde_json::to_value(profile) {
        Ok(value) => camelize(value),
        // `ActiveProfile` is a plain data struct; serialisation cannot fail. Keep a typed
        // placeholder rather than a panic so a future field can never take the server down.
        Err(e) => {
            tracing::warn!(target: "audit", "profile serialisation failed: {e}");
            Json::Null
        }
    }
}

/// `telemetry_meta` payload: the profile's channels when it has any, else the sealed module
/// table (`config/telemetry/<蓝牙型号>.json`). Unknown channels fall through to `ch0xNN.fK`.
pub fn telemetry_meta(profile: &ActiveProfile, maps: &Maps) -> Json {
    if profile.telemetry_channels.is_empty() {
        return json!({ "channels": maps.telemetry.meta(), "source": "module_table" });
    }
    let channels: Vec<Json> = profile
        .telemetry_channels
        .iter()
        .map(|ch| {
            let series: Vec<Json> = ch
                .fields
                .iter()
                .enumerate()
                .map(|(index, field)| {
                    json!({
                        "id": field.key,
                        "name": field.label,
                        "unit": field.unit,
                        "displayUnit": field.display_unit,
                        "kind": field.kind,
                        "wrapMod": field.wrap_mod,
                        "decimals": field.decimals,
                        "index": index,
                    })
                })
                .collect();
            json!({ "ch": ch.ch, "name": ch.name, "label": ch.label, "series": series })
        })
        .collect();
    json!({ "channels": channels, "source": "profile" })
}

/// One `ActionView` (contract §2). `NO_RESULT_BYTE` (255) + `unconfirmed` marks a command whose
/// ACK never came: the UI must say "可能已执行", never retry a non-idempotent motion command.
pub fn action_view(outcome: &ActionOutcome) -> Json {
    json!({
        "cmd": outcome.cmd,
        "seq": outcome.seq,
        "result": outcome.result,
        "ok": outcome.ok,
        "attempts": outcome.attempts,
        "unconfirmed": outcome.unconfirmed,
        "motorId": outcome.motor_id,
        "mode": outcome.mode,
        "clampedDeg": outcome.clamped_deg,
        "message": outcome.message,
        "latency": latency_view(&outcome.latency),
    })
}

fn latency_view(latency: &session::ActionLatency) -> Json {
    json!({
        "sentToAckMs": latency.sent_to_ack_ms,
        "ackToMotionMs": latency.ack_to_motion_ms,
        "sentToMotionMs": latency.sent_to_motion_ms,
        "pingRttMs": latency.ping_rtt_ms,
    })
}

/// `estop` (contract §3). `source` is `host` (we issued it) or `device` (derived from a STATE
/// push naming one of `0x02/0x07/0x08/0x10/0x11/0x12`).
pub fn estop_view(source: &'static str, reason: u8, label: &str) -> Json {
    json!({ "source": source, "reason": reason, "reasonLabel": label })
}

/// `autotune.status` (contract §2, aligned with the frozen `session::TuneStatus`).
pub fn autotune_status_view(run_id: u32, status: &TuneStatus) -> Json {
    json!({
        "runId": run_id,
        "phase": status.phase,
        "round": status.round,
        "maxRounds": status.max_rounds,
        "stepIndex": status.step_index,
        "fitted": status.fitted,
        "lastOvershootPct": status.last_overshoot_pct,
        "abort": status.abort,
        "message": status.message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camelize_rewrites_keys_and_keeps_order() {
        let value = json!({
            "telemetry_channels": [{ "rate_divisor": 2, "fixedHz": 10.0, "fields": [] }],
            "action_timeout_ms": 250,
            "caps": 0,
        });
        let out = camelize(value);
        let obj = out.as_object().unwrap();
        assert!(obj.contains_key("telemetryChannels"));
        assert!(obj.contains_key("actionTimeoutMs"));
        assert_eq!(obj["telemetryChannels"][0]["rateDivisor"], 2);
        assert_eq!(obj["telemetryChannels"][0]["fixedHz"], 10.0);
    }

    #[test]
    fn generic_profile_view_is_camel_case_and_channel_free() {
        let view = profile_view(&ActiveProfile::generic_v1_2());
        assert!(view.get("profileVersion").is_some());
        assert!(view.get("actionTimeoutMs").is_some());
        assert_eq!(view["telemetryChannels"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn camel_key_leaves_already_camel_keys_alone() {
        assert_eq!(camel_key("rateDivisor"), "rateDivisor");
        assert_eq!(camel_key("a_b_c"), "aBC");
        assert_eq!(camel_key("trailing_"), "trailing");
    }
}
