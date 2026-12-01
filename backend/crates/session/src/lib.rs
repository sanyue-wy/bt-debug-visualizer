//! Downstream orchestration (R12, R25, appendix A §4/§8; AC-11–AC-15, AC-26, AC-40).
//!
//! - [`assoc`] — the request/response associator: seq allocation, pending map, timeout retry
//!   and unmatched-response handling.
//! - [`paramset`] — the local parameter-set payload, readback diff and version rules.
//!
//! Business orchestration (single write, group download, readback, calibration) lives in
//! `bt-debugd`'s host service and uses these two building blocks.

pub mod assoc;
pub mod autotune;
pub mod ops;
pub mod paramset;

pub use assoc::{Client, ClientError, Disposition, RequestClass, RetryPolicy};
pub use autotune::{
    AutoTuner, MotionTuner, ParamFit, TuneAbort, TuneCommand, TuneConfirm, TunePhase, TuneRequest, TuneStatus,
    TuneStep, UnsupportedTuner,
};
pub use ops::{
    servo_param_id, ActionLatency, ActionOutcome, BatchOutcome, CalibReply, HelloReport, OpsError, ReadOutcome,
    ServoOutcome, Session, WriteOutcome, MAX_SERVOS,
};
pub use paramset::{ChangeEntry, ChangeResult, DiffEntry, DiffKind, ParamSet, StoredValue};
