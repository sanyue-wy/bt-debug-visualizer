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
