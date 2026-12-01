//! Auto-tune extension point (AC-34, R20 exclusion).
//!
//! The first release ships **only the interface**: [`UnsupportedTuner`] answers every request with
//! 2004 (unsupported). A later release can implement [`AutoTuner`] without touching the download
//! path, the parameter-set rules or the frontend contract.

use crate::ops::{OpsError, Session};
use serde::Serialize;

/// What the caller wants tuned. Kept deliberately small: a group plus the parameter ids that the
/// future algorithm may adjust.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TuneRequest {
    pub group: String,
    pub params: Vec<String>,
}

/// One progress step. A future implementation can emit these while it converges.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TuneStep {
    pub iteration: u32,
    pub message: String,
}

/// Extension trait for auto-tuning. `supported()` lets the UI grey out the entry without probing.
pub trait AutoTuner {
    fn supported(&self) -> bool {
        false
    }

    fn start(&mut self, _session: &mut Session, _request: TuneRequest) -> Result<Vec<TuneStep>, OpsError> {
        Err(unsupported())
    }
}

/// The single rejection path for this release (2004), shared by the trait default and the host.
pub fn unsupported() -> OpsError {
    OpsError::new(errors::UNSUPPORTED_PARAM, "首版不提供自动整定，仅保留扩展接口（AC-34）")
}

/// The only implementation shipped in this release.
pub struct UnsupportedTuner;

impl AutoTuner for UnsupportedTuner {}

// ---------------------------------------------------------------------------
// v1.3 configuration-driven auto-tuner (Wave 1 signature lock, bodies in Wave 2 / T3)
//
// The v1.2 trait above is blocking and takes `&mut Session`; the v1.3 actions are async and
// may be re-sent only on their own schedule. So the real tuner is a **pure state machine**:
// it never touches a transport. The host (Wave 3 pipeline) feeds it telemetry samples and
// action results, executes the [`TuneCommand`]s it returns, and persists what `fitted()`
// reports once the operator confirms.
// ---------------------------------------------------------------------------

/// One command the tuner wants the host to perform.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TuneCommand {
    /// `0x32` step, or the return-to-rest move between steps.
    MotorCtrl { motor_id: u8, mode: u8, target: f32, timeout_ms: u16 },
    /// `CMD_SET (0x11)` of one loop constant — RAM only until the operator commits.
    WriteParam { id: String, value: f32 },
    /// Read one parameter back to confirm the write took effect.
    ReadParam { id: String },
    /// `CMD_ESTOP (0x31)` — the only abort path.
    Estop { reason: TuneAbort },
}

/// Why a run was aborted (never optional: an abort always names a cause).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TuneAbort {
    /// One round overshot `autotune.max_overshoot_pct`.
    Overshoot,
    /// The measurement channel stopped producing samples.
    FeedbackLost,
    /// Accumulated travel reached `autotune.soft_limit_mm` (lift).
    SoftLimit,
    /// Operator pressed cancel.
    Cancelled,
    /// The link dropped.
    LinkLost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TunePhase {
    Idle,
    /// Safety preconditions being checked before the first step.
    Precheck,
    /// Applying a step and collecting its response.
    Stepping,
    /// Fitting the first-order lag and computing new gains.
    Fitting,
    /// Writing the new gains to RAM.
    Applying,
    /// Re-measuring with the new gains.
    Verifying,
    Done,
    Aborted,
}

/// Fitted gains of one loop, ready for `autotune.commit`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ParamFit {
    pub id: String,
    pub kp: f32,
    pub ki: f32,
    pub kd: f32,
}

/// What the UI shows while a run is live (`autotune.status`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TuneStatus {
    pub phase: TunePhase,
    pub round: u32,
    pub max_rounds: u32,
    /// Index into `autotune.step_sizes` for the step in flight.
    pub step_index: usize,
    pub fitted: Vec<ParamFit>,
    pub last_overshoot_pct: Option<f32>,
    pub abort: Option<TuneAbort>,
    pub message: Option<String>,
}

/// Operator confirmations from the `autotune.start` request (actuator-specific).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TuneConfirm {
    pub wheels_off_ground: bool,
    pub homed: bool,
    pub start_mid_travel: bool,
}

/// Configuration-driven auto-tuner (appendix A v1.3 §3/§4 + `ActiveProfile.autotune`).
///
/// Wave 1 freezes this API so the host routing (Wave 3) and the tests (Wave 2, T3) can be
/// written against it: `new` refuses an unsafe or disabled run, `on_telemetry` / `on_result` /
/// `on_tick` are the three inputs, and every return value is a list of [`TuneCommand`]s to run.
pub struct MotionTuner {
    _private: (),
}

impl MotionTuner {
    /// Refuse (`2007`) when the profile disables auto-tune or a safety precondition is unmet.
    ///
    /// Actuator rules (appendix A v1.3 + prompt §4):
    /// * chassis — the operator must confirm the wheels are off the ground;
    /// * lift — homed, starting mid-travel, alternating steps, soft-limit guard armed.
    pub fn new(_profile: &pdef::ActiveProfile, _confirm: TuneConfirm) -> Result<Self, OpsError> {
        todo!("T3 (wave2/autotune): 前置条件校验 + 状态机初始化")
    }

    pub fn status(&self) -> TuneStatus {
        todo!("T3 (wave2/autotune)")
    }

    /// Feed one `CMD_TELEMETRY (0x41)` sample (`ch = 0x11` carries target/measured).
    pub fn on_telemetry(&mut self, _ch: u8, _ts_ms: u32, _values: &[f32]) -> Vec<TuneCommand> {
        todo!("T3 (wave2/autotune): 一阶滞后拟合 + SIMC/IMC 更新 Kp/Ki")
    }

    /// Feed the outcome of a command the host executed.
    pub fn on_result(&mut self, _cmd: &TuneCommand, _accepted: bool) -> Vec<TuneCommand> {
        todo!("T3 (wave2/autotune)")
    }

    /// Deadline-driven transitions (step hold, settle window) — no transport involved.
    pub fn on_tick(&mut self, _now_ms: u64) -> Vec<TuneCommand> {
        todo!("T3 (wave2/autotune)")
    }

    /// Operator cancel: always `Estop { reason: Cancelled }` plus the rollback writes.
    pub fn cancel(&mut self) -> Vec<TuneCommand> {
        todo!("T3 (wave2/autotune)")
    }

    /// Gains to persist on `autotune.commit` (`saveToFlash` still decides RAM vs Flash).
    pub fn fitted(&self) -> Vec<ParamFit> {
        todo!("T3 (wave2/autotune)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_tuner_reports_unsupported_and_returns_2004() {
        let tuner = UnsupportedTuner;
        assert!(!tuner.supported());
        assert_eq!(unsupported().code, 2004);
    }
}
