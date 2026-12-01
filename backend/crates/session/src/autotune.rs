//! Auto-tune extension point (AC-34, R20 exclusion).
//!
//! The first release ships **only the interface**: [`UnsupportedTuner`] answers every request with
//! 2004 (unsupported). A later release can implement [`AutoTuner`] without touching the download
//! path, the parameter-set rules or the frontend contract.
//!
//! ## v1.3 `MotionTuner` design notes (Wave 2 / T3)
//!
//! * **Pure state machine** — no transport, no I/O, no async. The host feeds `0x11` samples via
//!   [`MotionTuner::on_telemetry`], command results via [`MotionTuner::on_result`] and time via
//!   [`MotionTuner::on_tick`]; it executes every returned [`TuneCommand`] and persists
//!   [`MotionTuner::fitted`] only after the operator confirms (`autotune.commit`).
//! * **Step mode** — identification uses `0x32` `mode = 1` (speed): an open-loop bump on the speed
//!   command, amplitude cycling `autotune.step_sizes`, direction alternating. The mode is the
//!   single [`identification_mode`] value, and `new` refuses a target motor that does not declare
//!   it (Example_Car's lift accepts only 0/2, so lift identification needs position steps —
//!   not yet implemented, refused up front rather than aborted mid-run).
//! * **Fitting** — first-order-plus-dead-time `K e^{-Ls} / (τ s + 1)`: `K` from the step amplitude,
//!   `L` from the first sample past 5 % of the total change, `τ` by least squares on `-ln(1-r)`.
//!   Only samples inside the commanded **hold window** are used (after the stop the plant decays).
//! * **SIMC/IMC** — `λ = max(L, 0.1τ)`, `Kp = τ / (K (λ + L))`, `Ti = τ`, `Ki = Kp / Ti`, `Kd = 0`.
//!   Chassis and lift are both derived from the same fitted `speed_loop` triple.
//! * **`ParamFit.id`** — each loop is labelled `"speed_loop"` / `"position_loop"`; the concrete
//!   `ParamTriple` ids are what the `WriteParam` commands carry.
//! * **Rollback** — the tuner never invents parameter values. An abort emits `Estop` plus, *only
//!   if* the host seeded [`MotionTuner::set_baseline`] with the read-back effective values, the
//!   restoring `WriteParam`s (RAM only). An unseeded abort skips the rollback and says so in
//!   [`TuneStatus::message`] so the operator confirms the loop state by hand.

use crate::ops::{OpsError, Session};
use pdef::{AutotuneActuator, ParamTriple};
use protocol::{MOTOR_MODE_SPEED, TELEM_CH_MOTOR};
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
    // --- configuration snapshot (immutable for the life of one run) ---
    actuator: AutotuneActuator,
    motor_id: u8,
    step_sizes: Vec<f32>,
    step_hold_ms: u32,
    settle_ms: u32,
    max_overshoot_pct: f32,
    speed_loop: ParamTriple,
    position_loop: ParamTriple,
    soft_limit_mm: Option<f32>,
    max_rounds: u32,
    /// Step hold + settle + a fixed margin; no sample for longer than this aborts the run.
    feedback_timeout_ms: u64,
    // --- live phase machine ---
    phase: TunePhase,
    round: u32,
    step_index: usize,
    /// `true` while the step in flight is the post-write verification step.
    verify: bool,
    fitted: Vec<ParamFit>,
    last_overshoot_pct: Option<f32>,
    abort: Option<TuneAbort>,
    message: Option<String>,
    aborted: bool,
    /// Highest timestamp observed from either a tick or a telemetry sample.
    now_ms: u64,
    // --- per-step measurement bookkeeping ---
    samples: Vec<Sample>,
    step_target: f32,
    step_started_ms: u64,
    step_stopped: bool,
    settle_started_ms: u64,
    last_sample_ms: u64,
    peak_measured: f32,
    accum_travel_mm: f32,
    last_meas_ts: Option<u32>,
    last_encoder: Option<u32>,
    /// Wrap-corrected running encoder count (diagnostic; mm guard uses `measured` integration).
    encoder_wrapped_total: i64,
    // --- gain application bookkeeping ---
    /// Host-supplied rollback baseline: the effective loop values read back (GET) before the run.
    /// Empty means "not seeded" — see [`MotionTuner::set_baseline`]; the tuner then aborts without
    /// emitting any `WriteParam` rather than inventing a value.
    baseline: Vec<(String, f32)>,
    pending_writes: usize,
}

/// One `0x11` sample kept for fitting: wire timestamp and the measured value.
#[derive(Debug, Clone, Copy)]
struct Sample {
    ts_ms: u32,
    measured: f32,
}

/// A first-order-plus-dead-time fit `K e^{-L s} / (τ s + 1)`.
#[derive(Debug, Clone, Copy)]
struct Fit {
    k: f32,
    tau: f32,
    dead: f32,
}

/// Firmware watchdog grace (appendix A §2 uses 1500 ms); we add it to the step window.
const FEEDBACK_MARGIN_MS: u64 = 1000;
/// Overshoot threshold used when the profile leaves `max_overshoot_pct` at or below zero.
const DEFAULT_OVERSHOOT_PCT: f32 = 50.0;
/// Below this many samples no fit is attempted (keep it deterministic, no flaky early fits).
const MIN_FIT_SAMPLES: usize = 5;

impl MotionTuner {
    /// Refuse (`2007`) when the profile disables auto-tune or a safety precondition is unmet.
    ///
    /// Actuator rules (appendix A v1.3 + prompt §4):
    /// * chassis — the operator must confirm the wheels are off the ground;
    /// * lift — homed, starting mid-travel, alternating steps, soft-limit guard armed.
    pub fn new(profile: &pdef::ActiveProfile, confirm: TuneConfirm) -> Result<Self, OpsError> {
        let cfg = &profile.autotune;
        if !cfg.enabled {
            return Err(tune_refuse("设备配置未启用自动整定（autotune.enabled=false）"));
        }
        if cfg.step_sizes.is_empty() {
            return Err(tune_refuse("自动整定未配置阶跃幅度（autotune.step_sizes 为空）"));
        }
        let Some(motor) = profile.motor(cfg.motor_id) else {
            return Err(tune_refuse(format!(
                "自动整定目标电机 motor_id={} 不在设备配置的 motors 中",
                cfg.motor_id
            )));
        };
        // Identification sends `0x32 mode = identification_mode()` at the target. If the negotiated
        // profile does not declare that mode for this motor, the firmware answers `OutOfRange` /
        // `Unsupported` (Example_Car's lift accepts only 0/2, so `mode = 1` is refused) and the run
        // dies on its first command — after the mechanism may already have been commanded. Refuse
        // here instead, where nothing has moved yet.
        let ident_mode = identification_mode();
        if !motor.modes.contains(&ident_mode) {
            return Err(tune_refuse(format!(
                "目标电机 motor_id={} 未声明识别所需的 mode={}（本机型声明的模式：{:?}）",
                cfg.motor_id, ident_mode, motor.modes
            )));
        }
        match cfg.actuator {
            AutotuneActuator::Chassis => {
                if !confirm.wheels_off_ground {
                    return Err(tune_refuse("底盘整定要求操作员确认车轮已离地（confirm.wheels_off_ground=false）"));
                }
            }
            AutotuneActuator::Lift => {
                if !confirm.homed {
                    return Err(tune_refuse("升降整定要求机构已回零（confirm.homed=false）"));
                }
                if !confirm.start_mid_travel {
                    return Err(tune_refuse("升降整定要求从行程中部出发（confirm.start_mid_travel=false）"));
                }
                if cfg.soft_limit_mm.is_none() {
                    return Err(tune_refuse("升降整定要求配置软限位（autotune.soft_limit_mm 缺失）"));
                }
            }
        }

        let max_overshoot_pct =
            if cfg.max_overshoot_pct > 0.0 { cfg.max_overshoot_pct } else { DEFAULT_OVERSHOOT_PCT };
        Ok(Self {
            actuator: cfg.actuator,
            motor_id: cfg.motor_id,
            step_sizes: cfg.step_sizes.clone(),
            step_hold_ms: cfg.step_hold_ms,
            settle_ms: cfg.settle_ms,
            max_overshoot_pct,
            speed_loop: cfg.speed_loop.clone(),
            position_loop: cfg.position_loop.clone(),
            soft_limit_mm: cfg.soft_limit_mm,
            max_rounds: cfg.max_rounds.max(1),
            feedback_timeout_ms: cfg.step_hold_ms as u64 + cfg.settle_ms as u64 + FEEDBACK_MARGIN_MS,
            phase: TunePhase::Precheck,
            round: 1,
            step_index: 0,
            verify: false,
            fitted: Vec::new(),
            last_overshoot_pct: None,
            abort: None,
            message: None,
            aborted: false,
            now_ms: 0,
            samples: Vec::new(),
            step_target: 0.0,
            step_started_ms: 0,
            step_stopped: false,
            settle_started_ms: 0,
            last_sample_ms: 0,
            peak_measured: 0.0,
            accum_travel_mm: 0.0,
            last_meas_ts: None,
            last_encoder: None,
            encoder_wrapped_total: 0,
            baseline: Vec::new(),
            pending_writes: 0,
        })
    }

    pub fn status(&self) -> TuneStatus {
        TuneStatus {
            phase: self.phase,
            round: self.round,
            max_rounds: self.max_rounds,
            step_index: self.step_index,
            fitted: self.fitted.clone(),
            last_overshoot_pct: self.last_overshoot_pct,
            abort: self.abort,
            message: self.message.clone(),
        }
    }

    /// Feed one `CMD_TELEMETRY (0x41)` sample (`ch = 0x11` carries target/measured).
    pub fn on_telemetry(&mut self, ch: u8, ts_ms: u32, values: &[f32]) -> Vec<TuneCommand> {
        if self.aborted {
            return Vec::new();
        }
        // Only the motor channel drives the tuner; every other channel is ignored.
        if ch != TELEM_CH_MOTOR {
            return Vec::new();
        }
        self.now_ms = self.now_ms.max(ts_ms as u64);
        if !matches!(self.phase, TunePhase::Stepping | TunePhase::Verifying) {
            return Vec::new();
        }
        // `[motor_id, target, measured, output_pct, encoder_count]` (appendix A §4).
        if values.len() < 5 {
            return Vec::new();
        }
        let motor = values[0];
        let measured = values[2];
        if !motor.is_finite() || !measured.is_finite() || motor.round() as i64 != self.motor_id as i64 {
            return Vec::new();
        }
        // Out-of-order / duplicate / pre-step samples are dropped rather than trusted.
        if (ts_ms as u64) < self.step_started_ms {
            return Vec::new();
        }
        if self.last_meas_ts.is_some() && ts_ms <= self.last_sample_ms as u32 {
            return Vec::new();
        }

        // Lift travel guard: integrate |measured| over the sample interval (mm).
        if let Some(prev_ts) = self.last_meas_ts {
            let dt_s = (ts_ms as i64 - prev_ts as i64).max(0) as f32 / 1000.0;
            self.accum_travel_mm += measured.abs() * dt_s;
        }
        self.last_meas_ts = Some(ts_ms);
        self.update_encoder(values[4]);

        self.samples.push(Sample { ts_ms, measured });
        self.last_sample_ms = ts_ms as u64;
        if measured.abs() > self.peak_measured.abs() {
            self.peak_measured = measured;
        }

        // Physical guard first: accumulated travel reaching the soft limit is the hard abort.
        if let (AutotuneActuator::Lift, Some(limit)) = (self.actuator, self.soft_limit_mm) {
            if self.accum_travel_mm >= limit {
                return self.abort_run(
                    TuneAbort::SoftLimit,
                    format!("累计位移 {:.1}mm 达到软限位 {:.1}mm", self.accum_travel_mm, limit),
                );
            }
        }

        // Round overshoot guard, in percent of the commanded step amplitude.
        let amp = self.step_target.abs();
        if amp > 1e-3 {
            let over_pct = (measured.abs() - amp) / amp * 100.0;
            self.last_overshoot_pct = Some(over_pct.max(0.0));
            if over_pct > self.max_overshoot_pct {
                return self.abort_run(
                    TuneAbort::Overshoot,
                    format!("超调 {:.1}% 超过上限 {:.1}%", over_pct, self.max_overshoot_pct),
                );
            }
        }
        Vec::new()
    }

    /// Feed the outcome of a command the host executed.
    pub fn on_result(&mut self, cmd: &TuneCommand, accepted: bool) -> Vec<TuneCommand> {
        if self.aborted {
            return Vec::new();
        }
        match cmd {
            TuneCommand::WriteParam { .. } => {
                if self.phase != TunePhase::Applying {
                    return Vec::new();
                }
                if !accepted {
                    return self.abort_run(TuneAbort::LinkLost, "参数写入被设备拒绝（RAM 回滚）");
                }
                self.pending_writes = self.pending_writes.saturating_sub(1);
                if self.pending_writes == 0 {
                    self.begin_verify()
                } else {
                    Vec::new()
                }
            }
            TuneCommand::MotorCtrl { .. } => {
                if !accepted {
                    return self.abort_run(TuneAbort::LinkLost, "运动指令被设备拒绝");
                }
                Vec::new()
            }
            TuneCommand::ReadParam { .. } | TuneCommand::Estop { .. } => Vec::new(),
        }
    }

    /// Deadline-driven transitions (step hold, settle window) — no transport involved.
    pub fn on_tick(&mut self, now_ms: u64) -> Vec<TuneCommand> {
        self.now_ms = self.now_ms.max(now_ms);
        if self.aborted {
            return Vec::new();
        }
        match self.phase {
            TunePhase::Precheck => {
                self.verify = false;
                self.round = 1;
                self.step_index = 0;
                self.emit_step(now_ms)
            }
            TunePhase::Stepping | TunePhase::Verifying => {
                if now_ms > self.last_sample_ms + self.feedback_timeout_ms {
                    return self.abort_run(TuneAbort::FeedbackLost, "遥测中断：约定时间内未收到 0x11 样本");
                }
                if !self.step_stopped {
                    if now_ms >= self.step_started_ms + self.step_hold_ms as u64 {
                        self.step_stopped = true;
                        self.settle_started_ms = now_ms;
                        return vec![TuneCommand::MotorCtrl {
                            motor_id: self.motor_id,
                            mode: 0,
                            target: 0.0,
                            timeout_ms: 0,
                        }];
                    }
                    Vec::new()
                } else if now_ms >= self.settle_started_ms + self.settle_ms as u64 {
                    self.finish_step()
                } else {
                    Vec::new()
                }
            }
            TunePhase::Applying | TunePhase::Fitting | TunePhase::Idle | TunePhase::Done | TunePhase::Aborted => {
                Vec::new()
            }
        }
    }

    /// Operator cancel: `Estop { reason: Cancelled }` plus the baseline rollback writes when a
    /// baseline was seeded (see [`Self::set_baseline`]).
    pub fn cancel(&mut self) -> Vec<TuneCommand> {
        if self.aborted {
            return Vec::new();
        }
        self.abort_run(TuneAbort::Cancelled, "操作员取消了整定")
    }

    /// Gains to persist on `autotune.commit` (`saveToFlash` still decides RAM vs Flash).
    pub fn fitted(&self) -> Vec<ParamFit> {
        self.fitted.clone()
    }

    /// Seed the rollback baseline with the loop values the host read back (GET) before the run.
    ///
    /// Only ids that match one of the two loops' `ParamTriple` entries are kept, so the restoring
    /// `WriteParam`s stay aligned with the ids the tuner writes. Until this is called, `cancel` and
    /// every abort emit `Estop` **without** any `WriteParam` — the tuner never invents a value —
    /// and note "未提供回滚基准（set_baseline）" in [`TuneStatus::message`].
    pub fn set_baseline(&mut self, values: &[(String, f32)]) {
        let known = [
            &self.speed_loop.kp,
            &self.speed_loop.ki,
            &self.speed_loop.kd,
            &self.position_loop.kp,
            &self.position_loop.ki,
            &self.position_loop.kd,
        ];
        self.baseline = values
            .iter()
            .filter(|(id, _)| known.iter().any(|k| k.as_str() == id.as_str()))
            .cloned()
            .collect();
    }

    // --- private state machine helpers ------------------------------------------------

    /// Arm and emit one step. Direction alternates with `step_index`; the amplitude cycles the
    /// profile's `step_sizes`.
    fn emit_step(&mut self, now_ms: u64) -> Vec<TuneCommand> {
        let sign = if self.step_index.is_multiple_of(2) { 1.0 } else { -1.0 };
        let amp = self.step_sizes[self.step_index % self.step_sizes.len()];
        self.step_target = amp * sign;
        self.peak_measured = 0.0;
        self.samples.clear();
        self.step_started_ms = now_ms;
        self.settle_started_ms = now_ms;
        self.step_stopped = false;
        self.last_sample_ms = now_ms;
        self.last_meas_ts = None;
        self.last_encoder = None;
        self.phase = if self.verify { TunePhase::Verifying } else { TunePhase::Stepping };
        vec![TuneCommand::MotorCtrl {
            motor_id: self.motor_id,
            mode: identification_mode(),
            target: self.step_target,
            timeout_ms: self.step_hold_ms.min(u16::MAX as u32) as u16,
        }]
    }

    /// Both the hold window and the settle window have elapsed: fit and branch.
    fn finish_step(&mut self) -> Vec<TuneCommand> {
        self.phase = TunePhase::Fitting;
        // Fit on the commanded hold window only: after the stop the plant decays, so samples
        // taken during settle would drag the steady-state estimate back toward zero.
        let hold_end = self.step_started_ms + self.step_hold_ms as u64;
        let window: Vec<Sample> =
            self.samples.iter().copied().filter(|s| s.ts_ms as u64 <= hold_end).collect();
        let target = self.step_target;
        let start = self.step_started_ms;

        match fit_first_order(&window, target, start) {
            Some(fit) if fit.k > 0.0 => {
                let (kp, ki) = simc_pi(fit.k, fit.tau, fit.dead);
                if !(kp.is_finite() && ki.is_finite() && kp > 0.0 && ki > 0.0) {
                    return self.next_round_or_done("SIMC 计算得到的环路增益非有限正数");
                }
                self.fitted = vec![
                    ParamFit { id: "speed_loop".to_string(), kp, ki, kd: 0.0 },
                    ParamFit { id: "position_loop".to_string(), kp, ki, kd: 0.0 },
                ];
                if self.verify {
                    self.phase = TunePhase::Done;
                    self.message = Some(format!(
                        "整定收敛（K={:.3}, τ={:.3}s, L={:.3}s）",
                        fit.k, fit.tau, fit.dead
                    ));
                    Vec::new()
                } else {
                    self.apply_gains()
                }
            }
            _ => self.next_round_or_done("阶跃响应样本不足或拟合失败"),
        }
    }

    /// Write the fitted gains to RAM and wait for the host to confirm each write.
    fn apply_gains(&mut self) -> Vec<TuneCommand> {
        let (kp, ki) = match self.fitted.first() {
            Some(f) => (f.kp, f.ki),
            None => return self.next_round_or_done("无可写入的拟合结果"),
        };
        let gains = vec![
            (self.speed_loop.kp.clone(), kp),
            (self.speed_loop.ki.clone(), ki),
            (self.speed_loop.kd.clone(), 0.0),
            (self.position_loop.kp.clone(), kp),
            (self.position_loop.ki.clone(), ki),
            (self.position_loop.kd.clone(), 0.0),
        ];
        self.pending_writes = gains.len();
        self.phase = TunePhase::Applying;
        gains.into_iter().map(|(id, value)| TuneCommand::WriteParam { id, value }).collect()
    }

    /// All writes landed: re-measure with the new gains (the `Verifying` phase).
    fn begin_verify(&mut self) -> Vec<TuneCommand> {
        self.verify = true;
        self.step_index += 1;
        self.emit_step(self.now_ms)
    }

    /// Fit failed or was degenerate: start another round if we have budget, else finish.
    fn next_round_or_done(&mut self, msg: &str) -> Vec<TuneCommand> {
        if self.round >= self.max_rounds {
            self.phase = TunePhase::Done;
            self.message =
                Some(format!("达到最大轮次 {} 仍未能完成拟合：{}", self.max_rounds, msg));
            return Vec::new();
        }
        self.round += 1;
        self.step_index += 1;
        self.verify = false;
        self.emit_step(self.now_ms)
    }

    /// Terminal abort: `Estop` first (safety), then the RAM rollback writes — but only against a
    /// host-seeded baseline. With no baseline we never invent a value: we skip the writes and say
    /// so, so the operator confirms the loop state by hand.
    fn abort_run(&mut self, reason: TuneAbort, message: impl Into<String>) -> Vec<TuneCommand> {
        self.aborted = true;
        self.phase = TunePhase::Aborted;
        self.abort = Some(reason);
        self.pending_writes = 0;
        let base = message.into();
        let mut out = Vec::with_capacity(1 + self.baseline.len());
        out.push(TuneCommand::Estop { reason });
        if self.baseline.is_empty() {
            self.message = Some(format!(
                "{base}；未提供回滚基准（set_baseline），已跳过参数回滚，请人工确认"
            ));
        } else {
            self.message = Some(base);
            for (id, value) in &self.baseline {
                out.push(TuneCommand::WriteParam { id: id.clone(), value: *value });
            }
        }
        out
    }

    /// Wrap-corrected (mod 2^24) encoder delta, kept for diagnostics. The soft-limit guard uses
    /// |measured| integration because it needs no model-specific counts-per-mm constant.
    fn update_encoder(&mut self, raw: f32) {
        if !raw.is_finite() {
            return;
        }
        let cur = (raw as i64 & 0x00FF_FFFF) as u32;
        if let Some(prev) = self.last_encoder {
            let delta = cur.wrapping_sub(prev) & 0x00FF_FFFF;
            let signed = if delta >= 0x0080_0000 { delta as i64 - 0x0100_0000 } else { delta as i64 };
            self.encoder_wrapped_total += signed;
        }
        self.last_encoder = Some(cur);
    }
}

/// The single rejection code path for a bad auto-tune launch (2007).
/// The `0x32` mode the identification bump is sent with.
///
/// One source of truth: [`MotionTuner::emit_step`] sends it and [`MotionTuner::new`] refuses a run
/// whose target motor does not declare it, so the precondition cannot drift from the wire format.
///
/// Speed (mode 1) suits the chassis wheels. It does **not** suit every actuator — Example_Car's
/// lift answers modes 1/3 with `Unsupported` and accepts only 0 (stop) and 2 (position). A lift
/// therefore has to fail closed at [`MotionTuner::new`] until position-step identification
/// (mode 2, amplitudes already in `autotune.step_sizes` as mm) is implemented; silently sending
/// the speed bump would only produce a mid-run abort on real hardware.
fn identification_mode() -> u8 {
    MOTOR_MODE_SPEED
}

fn tune_refuse(message: impl Into<String>) -> OpsError {
    OpsError::new(errors::ILLEGAL_VALUE, format!("自动整定前置条件不满足：{}", message.into()))
}

/// Fit `K e^{-L s} / (τ s + 1)` to one step response. `None` when the samples cannot support a
/// trustworthy fit (too few, no excitation, wrong sign, degenerate regression).
fn fit_first_order(samples: &[Sample], step_target: f32, step_start_ms: u64) -> Option<Fit> {
    if samples.len() < MIN_FIT_SAMPLES || !step_target.is_finite() || step_target.abs() < 1e-3 {
        return None;
    }
    let y0 = samples[0].measured;
    let n = samples.len();
    let tail = (n / 5).max(1);
    let y_ss = samples[n - tail..].iter().map(|s| s.measured).sum::<f32>() / tail as f32;
    let dy = y_ss - y0;
    // The response must move in the commanded direction, and by a meaningful amount.
    if dy.abs() < 0.02 * step_target.abs() || dy.signum() != step_target.signum() {
        return None;
    }
    let k = dy / step_target;
    if !k.is_finite() || k <= 0.0 {
        return None;
    }

    // Dead time: first sample past 5 % of the total change.
    let thr = 0.05 * dy.abs();
    let t_move = samples
        .iter()
        .find(|s| (s.measured - y0).abs() > thr)
        .map(|s| s.ts_ms)
        .unwrap_or(samples[0].ts_ms);
    let dead = (t_move as i64 - step_start_ms as i64).max(0) as f32 / 1000.0;

    // Time constant: least squares of z = -ln(1 - r) against t over the useful rise region.
    let mut xs = Vec::new();
    let mut zs = Vec::new();
    for s in samples {
        let r = (s.measured - y0) / dy;
        if r > 0.05 && r < 0.95 {
            xs.push(s.ts_ms as f32 / 1000.0);
            zs.push(-(1.0 - r).ln());
        }
    }
    if xs.len() < MIN_FIT_SAMPLES {
        return None;
    }
    let (slope, _intercept) = linreg(&xs, &zs)?;
    if slope <= 1e-6 {
        return None;
    }
    let tau = 1.0 / slope;
    if !tau.is_finite() || tau <= 0.0 {
        return None;
    }
    Some(Fit { k, tau, dead })
}

/// Ordinary least squares `y = a x + b`; `None` for a degenerate (zero-variance) input.
fn linreg(xs: &[f32], ys: &[f32]) -> Option<(f32, f32)> {
    let n = xs.len();
    if n < 2 || n != ys.len() {
        return None;
    }
    let nf = n as f32;
    let sx: f32 = xs.iter().sum();
    let sy: f32 = ys.iter().sum();
    let sxx: f32 = xs.iter().map(|x| x * x).sum();
    let sxy: f32 = xs.iter().zip(ys).map(|(x, y)| x * y).sum();
    let denom = nf * sxx - sx * sx;
    if denom.abs() < 1e-9 {
        return None;
    }
    let a = (nf * sxy - sx * sy) / denom;
    let b = (sy - a * sx) / nf;
    Some((a, b))
}

/// SIMC / IMC PI tuning for a FOPDT model: `Kp = τ / (K (λ + L))`, `Ti = τ`, `Ki = Kp / Ti`.
/// `λ` defaults to the dead time `L` (the standard SIMC choice), floored at `0.1 τ` so a
/// (nearly) dead-time-free fit cannot produce an unbounded gain. The derivative term is dropped.
fn simc_pi(k: f32, tau: f32, dead: f32) -> (f32, f32) {
    let l = dead.max(0.0);
    let lambda = l.max(0.1 * tau).max(1e-3);
    let denom = (k * (lambda + l)).max(1e-3);
    let kp = tau / denom;
    let ti = tau.max(1e-3);
    (kp, kp / ti)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdef::ActiveProfile;

    // ------------------------------------------------------------------
    // Offline, deterministic test fixtures: a minimal-but-valid profile and
    // a fixed-seed first-order-lag motor. No transport, no clock, no randomness.
    // ------------------------------------------------------------------

    struct Spec {
        actuator: &'static str,
        motor_id: u8,
        step_sizes: &'static str,
        hold_ms: u32,
        settle_ms: u32,
        soft_limit: Option<f32>,
        enabled: bool,
        /// Declared `modes` of `motor_id = 4`. Defaults to the fixture's permissive set; a case
        /// that wants `Example_Car`'s real lift (only stop/position) narrows it to `[0, 2]`.
        lift_modes: &'static str,
    }

    impl Default for Spec {
        fn default() -> Self {
            Self {
                actuator: "chassis",
                motor_id: 0,
                step_sizes: "[100.0]",
                hold_ms: 1200,
                settle_ms: 150,
                soft_limit: None,
                enabled: true,
                lift_modes: "[0, 1, 2, 3]",
            }
        }
    }

    fn profile(spec: &Spec) -> ActiveProfile {
        let soft = match spec.soft_limit {
            Some(v) => format!("{v}"),
            None => "null".to_string(),
        };
        let lift_modes = spec.lift_modes;
        let json = format!(
            r#"{{
              "profile_version": 1,
              "device_model": "test_rig",
              "display_name": "Test Rig",
              "proto_ver": 259,
              "caps": 79,
              "business_types": ["car"],
              "chassis": {{
                "kind": "diff",
                "modes": [0, 1, 2],
                "max_distance_mm": 1000.0,
                "max_turn_deg": 360.0,
                "max_strafe_mm": 0.0,
                "speed_mmps": {{ "min": -400.0, "max": 400.0 }},
                "max_speed_mmps": 400.0
              }},
              "motors": [
                {{ "id": 0, "name": "wheel", "kind": "wheel", "modes": [0, 1, 3], "unit": "mm/s",
                   "limits": {{ "speed_mmps": {{ "min": -400.0, "max": 400.0 }},
                                "position_mm": {{ "min": 0.0, "max": 0.0 }},
                                "open_loop_pct": {{ "min": -100.0, "max": 100.0 }} }}, "encoder_cpr": 330 }},
                {{ "id": 4, "name": "lift", "kind": "lift", "modes": {lift_modes}, "unit": "mm/s",
                   "limits": {{ "speed_mmps": {{ "min": -200.0, "max": 200.0 }},
                                "position_mm": {{ "min": 0.0, "max": 300.0 }},
                                "open_loop_pct": {{ "min": -30.0, "max": 30.0 }} }}, "encoder_cpr": 1000 }}
              ],
              "autotune": {{
                "enabled": {enabled},
                "actuator": "{actuator}",
                "motor_id": {motor_id},
                "step_sizes": {step_sizes},
                "step_hold_ms": {hold},
                "settle_ms": {settle},
                "max_overshoot_pct": 50.0,
                "speed_loop": {{ "kp": "SPEED_KP", "ki": "SPEED_KI", "kd": "SPEED_KD" }},
                "position_loop": {{ "kp": "POS_KP", "ki": "POS_KI", "kd": "POS_KD" }},
                "soft_limit_mm": {soft},
                "max_rounds": 3,
                "preconditions": {{ "wheels_off_ground": true, "homed": true, "start_mid_travel": true, "soft_limit_guard": true }}
              }}
            }}"#,
            enabled = spec.enabled,
            actuator = spec.actuator,
            motor_id = spec.motor_id,
            step_sizes = spec.step_sizes,
            hold = spec.hold_ms,
            settle = spec.settle_ms,
            soft = soft,
        );
        ActiveProfile::from_json_str(&json).expect("test profile parses")
    }

    fn chassis_confirm() -> TuneConfirm {
        TuneConfirm { wheels_off_ground: true, homed: false, start_mid_travel: false }
    }

    /// First-order lag with pure input delay and fixed-seed noise: `y[k] = a y[k-1] +
    /// (1-a) K u[k-L] + noise`.
    struct LagMotor {
        k: f32,
        a: f32,
        dead_steps: usize,
        line: std::collections::VecDeque<f32>,
        y: f32,
        dt_ms: u32,
        noise: u32,
        noise_amp: f32,
    }

    impl LagMotor {
        fn new(k: f32, tau_ms: f32, dead_steps: usize, dt_ms: u32, noise_amp: f32, seed: u32) -> Self {
            let a = (-(dt_ms as f32) / tau_ms).exp();
            Self {
                k,
                a,
                dead_steps,
                line: std::collections::VecDeque::new(),
                y: 0.0,
                dt_ms,
                noise: seed,
                noise_amp,
            }
        }

        fn step(&mut self, u: f32) -> f32 {
            self.line.push_back(u);
            let u_d =
                if self.line.len() > self.dead_steps { self.line.pop_front().unwrap_or(0.0) } else { 0.0 };
            let target = self.k * u_d;
            self.y = self.a * self.y + (1.0 - self.a) * target;
            self.noise = self.noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let unit = ((self.noise >> 8) as f32) / (1u32 << 24) as f32; // [0, 1)
            self.y + (unit - 0.5) * 2.0 * self.noise_amp
        }
    }

    /// Drives a `MotionTuner` against a `LagMotor`, executing every returned command and feeding
    /// synthetic `0x11` samples on a fixed time step.
    struct Rig {
        tuner: MotionTuner,
        plant: LagMotor,
        t: u64,
        dt: u64,
        motor_id: u8,
        u: f32,
        enc: u32,
        targets: Vec<f32>,
    }

    impl Rig {
        fn new(prof: &ActiveProfile, confirm: TuneConfirm, plant: LagMotor, motor_id: u8) -> Self {
            let dt = plant.dt_ms as u64;
            Self {
                tuner: MotionTuner::new(prof, confirm).expect("preconditions hold"),
                plant,
                t: 0,
                dt,
                motor_id,
                u: 0.0,
                enc: 0,
                targets: Vec::new(),
            }
        }

        fn handle(&mut self, cmds: Vec<TuneCommand>) {
            for cmd in cmds {
                match cmd.clone() {
                    TuneCommand::MotorCtrl { mode, target, .. } => {
                        self.u = if mode == 0 { 0.0 } else { target };
                        if mode != 0 {
                            self.targets.push(target);
                        }
                    }
                    TuneCommand::WriteParam { .. } => {
                        let more = self.tuner.on_result(&cmd, true);
                        self.handle(more);
                    }
                    _ => {}
                }
            }
        }

        fn run(&mut self, max_iters: usize) {
            let start = self.tuner.on_tick(self.t);
            self.handle(start);
            for _ in 0..max_iters {
                if matches!(self.tuner.status().phase, TunePhase::Done | TunePhase::Aborted) {
                    break;
                }
                self.t += self.dt;
                let y = self.plant.step(self.u);
                self.enc = (self.enc + (y.abs() * 16.0) as u32) & 0x00FF_FFFF;
                let vals = [self.motor_id as f32, self.u, y, 50.0, self.enc as f32];
                let cmds = self.tuner.on_telemetry(protocol::TELEM_CH_MOTOR, self.t as u32, &vals);
                self.handle(cmds);
                let cmds = self.tuner.on_tick(self.t);
                self.handle(cmds);
            }
        }
    }

    #[test]
    fn default_tuner_reports_unsupported_and_returns_2004() {
        let tuner = UnsupportedTuner;
        assert!(!tuner.supported());
        assert_eq!(unsupported().code, 2004);
    }

    /// Distinct baseline values so a restore can be told apart from any computed gain.
    fn seeded_baseline() -> Vec<(String, f32)> {
        vec![
            ("SPEED_KP".to_string(), 1.5),
            ("SPEED_KI".to_string(), 0.25),
            ("SPEED_KD".to_string(), 0.0),
            ("POS_KP".to_string(), 3.0),
            ("POS_KI".to_string(), 0.5),
            ("POS_KD".to_string(), 0.0),
        ]
    }

    fn rollback_writes(out: &[TuneCommand]) -> Vec<(String, f32)> {
        out.iter()
            .filter_map(|c| match c {
                TuneCommand::WriteParam { id, value } => Some((id.clone(), *value)),
                _ => None,
            })
            .collect()
    }

    // ① normal convergence: the fitted Kp/Ki land in the same order of magnitude as the SIMC
    //    reference for the true plant, and the run reaches `Done` inside `max_rounds`.
    #[test]
    fn converges_and_fits_gains_in_expected_order() {
        let prof = profile(&Spec::default());
        let mut rig = Rig::new(&prof, chassis_confirm(), LagMotor::new(1.0, 200.0, 3, 50, 0.2, 12345), 0);
        rig.run(4000);

        let st = rig.tuner.status();
        assert_eq!(st.phase, TunePhase::Done, "message = {:?}", st.message);
        assert!(st.round <= st.max_rounds);

        let fits = rig.tuner.fitted();
        assert_eq!(fits.len(), 2, "speed_loop 与 position_loop 都要给出");
        assert_eq!(fits[0].id, "speed_loop");
        assert_eq!(fits[1].id, "position_loop");

        // SIMC reference for the true plant K=1, τ=0.2 s, L≈0.2 s.
        let (ref_kp, ref_ki) = simc_pi(1.0, 0.2, 0.2);
        for f in &fits {
            assert!(f.kp > 0.1 * ref_kp && f.kp < 10.0 * ref_kp, "kp={} ref={}", f.kp, ref_kp);
            assert!(f.ki > 0.1 * ref_ki && f.ki < 10.0 * ref_ki, "ki={} ref={}", f.ki, ref_ki);
        }
    }

    // ② overshoot past `max_overshoot_pct` aborts immediately; with a seeded baseline the rollback
    //    writes restore exactly those read-back values.
    #[test]
    fn overshoot_aborts_and_rolls_back() {
        let prof = profile(&Spec::default());
        let mut tuner = MotionTuner::new(&prof, chassis_confirm()).unwrap();
        let baseline = seeded_baseline();
        tuner.set_baseline(&baseline);
        let step = tuner.on_tick(0);
        assert!(step.iter().any(|c| matches!(c, TuneCommand::MotorCtrl { mode, .. } if *mode != 0)));

        // measured = 250 against a 100 step ⇒ 150 % overshoot > 50 %.
        let out = tuner.on_telemetry(protocol::TELEM_CH_MOTOR, 50, &[0.0, 100.0, 250.0, 80.0, 0.0]);
        assert!(out.iter().any(|c| matches!(c, TuneCommand::Estop { reason: TuneAbort::Overshoot })));
        assert_eq!(rollback_writes(&out), baseline, "回滚写入必须等于播种基准");
        assert_eq!(tuner.status().phase, TunePhase::Aborted);
        assert_eq!(tuner.status().abort, Some(TuneAbort::Overshoot));
    }

    // ③ feedback loss (no 0x11 sample within the agreed window) aborts; without a seeded baseline
    //    it emits no WriteParam and explains the skip.
    #[test]
    fn feedback_loss_aborts_and_rolls_back() {
        let spec = Spec { hold_ms: 100, settle_ms: 20, ..Spec::default() };
        let prof = profile(&spec);
        let mut tuner = MotionTuner::new(&prof, chassis_confirm()).unwrap();
        let _ = tuner.on_tick(0);
        // timeout = 100 + 20 + 1000 = 1120 ms.
        let out = tuner.on_tick(1121);
        assert!(out.iter().any(|c| matches!(c, TuneCommand::Estop { reason: TuneAbort::FeedbackLost })));
        assert!(
            !out.iter().any(|c| matches!(c, TuneCommand::WriteParam { .. })),
            "未播种基准时不得凭空回滚参数"
        );
        assert_eq!(tuner.status().abort, Some(TuneAbort::FeedbackLost));
        assert!(tuner.status().message.is_some());
    }

    // ④ lift travel reaching the soft limit aborts immediately (lift compiles both guards).
    #[test]
    fn lift_soft_limit_aborts() {
        let spec = Spec {
            actuator: "lift",
            motor_id: 4,
            hold_ms: 1000,
            settle_ms: 50,
            soft_limit: Some(50.0),
            ..Spec::default()
        };
        let prof = profile(&spec);
        let confirm = TuneConfirm { wheels_off_ground: false, homed: true, start_mid_travel: true };
        let mut tuner = MotionTuner::new(&prof, confirm).unwrap();
        let _ = tuner.on_tick(0);

        let mut abort = Vec::new();
        for (i, ts) in [200u32, 400, 600, 800].iter().enumerate() {
            // measured 100 mm/s over 200 ms ⇒ 20 mm per sample; the 4th crosses the 50 mm limit.
            let enc = 1000u32 * (i as u32 + 1);
            let out = tuner.on_telemetry(protocol::TELEM_CH_MOTOR, *ts, &[4.0, 100.0, 100.0, 40.0, enc as f32]);
            if !out.is_empty() {
                abort = out;
                break;
            }
        }
        assert!(abort.iter().any(|c| matches!(c, TuneCommand::Estop { reason: TuneAbort::SoftLimit })));
        assert!(!abort.iter().any(|c| matches!(c, TuneCommand::WriteParam { .. })));
        assert_eq!(tuner.status().abort, Some(TuneAbort::SoftLimit));
    }

    // ⑤ every unmet precondition refuses the launch with 2007.
    #[test]
    fn preconditions_refuse_with_2007() {
        let confirm_ok = chassis_confirm();

        let cases: Vec<(ActiveProfile, TuneConfirm, &str)> = vec![
            (
                profile(&Spec { enabled: false, ..Spec::default() }),
                confirm_ok,
                "autotune disabled",
            ),
            (
                profile(&Spec { step_sizes: "[]", ..Spec::default() }),
                confirm_ok,
                "empty step_sizes",
            ),
            (
                profile(&Spec { motor_id: 9, ..Spec::default() }),
                confirm_ok,
                "unknown motor_id",
            ),
            (
                profile(&Spec::default()),
                TuneConfirm { wheels_off_ground: false, homed: false, start_mid_travel: false },
                "chassis not confirmed off ground",
            ),
            (
                profile(&Spec { actuator: "lift", motor_id: 4, soft_limit: Some(50.0), ..Spec::default() }),
                TuneConfirm { wheels_off_ground: false, homed: false, start_mid_travel: true },
                "lift not homed",
            ),
            (
                profile(&Spec { actuator: "lift", motor_id: 4, soft_limit: Some(50.0), ..Spec::default() }),
                TuneConfirm { wheels_off_ground: false, homed: true, start_mid_travel: false },
                "lift not mid-travel",
            ),
            (
                profile(&Spec { actuator: "lift", motor_id: 4, soft_limit: None, ..Spec::default() }),
                TuneConfirm { wheels_off_ground: false, homed: true, start_mid_travel: true },
                "lift without soft limit",
            ),
            (
                // Every other lift precondition satisfied: the only thing wrong is that the motor
                // does not accept the identification mode. `Example_Car`'s lift is exactly this
                // (stop/position only, `mode = 1` answered `Unsupported`), so the run is refused
                // here instead of aborting mid-run after the mechanism has been commanded.
                profile(&Spec {
                    actuator: "lift",
                    motor_id: 4,
                    soft_limit: Some(50.0),
                    lift_modes: "[0, 2]",
                    ..Spec::default()
                }),
                TuneConfirm { wheels_off_ground: false, homed: true, start_mid_travel: true },
                "lift motor rejects the identification mode",
            ),
        ];

        for (prof, confirm, label) in cases {
            let res = MotionTuner::new(&prof, confirm);
            assert!(res.is_err(), "case should be refused: {label}");
            let err = res.err().unwrap();
            assert_eq!(err.code, errors::ILLEGAL_VALUE, "case: {label}");
            assert_eq!(err.code, 2007, "case: {label}");
        }
    }

    // ⑥ consecutive steps alternate in sign (assert the direction sequence).
    #[test]
    fn steps_alternate_direction() {
        let prof = profile(&Spec::default());
        let mut rig = Rig::new(&prof, chassis_confirm(), LagMotor::new(1.0, 200.0, 3, 50, 0.2, 999), 0);
        rig.run(4000);

        assert!(rig.targets.len() >= 2, "至少应发出两次阶跃，实得 {:?}", rig.targets);
        assert!(rig.targets[0] > 0.0, "首个阶跃应为正，实得 {}", rig.targets[0]);
        assert!(rig.targets[1] < 0.0, "第二个阶跃应为反方向，实得 {}", rig.targets[1]);
    }

    // ⑦ abort with a seeded baseline restores exactly the read-back values (no invented gains).
    #[test]
    fn rollback_restores_seeded_baseline() {
        let prof = profile(&Spec::default());
        let mut tuner = MotionTuner::new(&prof, chassis_confirm()).unwrap();
        let baseline = seeded_baseline();
        tuner.set_baseline(&baseline);
        let _ = tuner.on_tick(0);
        let out = tuner.cancel();
        assert!(out.iter().any(|c| matches!(c, TuneCommand::Estop { reason: TuneAbort::Cancelled })));
        assert_eq!(rollback_writes(&out), baseline, "回滚值必须等于播种的基线值");
        assert_eq!(tuner.status().phase, TunePhase::Aborted);
    }

    // ⑧ abort with no seeded baseline emits no WriteParam and explains the skip in `message`.
    #[test]
    fn abort_without_baseline_skips_rollback_and_explains() {
        let prof = profile(&Spec::default());
        let mut tuner = MotionTuner::new(&prof, chassis_confirm()).unwrap();
        let _ = tuner.on_tick(0);
        let out = tuner.cancel();
        assert!(out.iter().any(|c| matches!(c, TuneCommand::Estop { reason: TuneAbort::Cancelled })));
        assert!(
            !out.iter().any(|c| matches!(c, TuneCommand::WriteParam { .. })),
            "未提供基线时绝不凭空写入回滚值"
        );
        let msg = tuner.status().message.expect("必须给出跳过回滚的说明");
        assert!(msg.contains("set_baseline"), "message 应说明未提供回滚基准：{msg}");
    }
}
