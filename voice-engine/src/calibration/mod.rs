//! V06C-EARLY: Interactive Voice Calibration Center + LLM-independent acoustic
//! test mode.
//!
//! Pure logic lives in `contract`, `meter`, `gates`, `phrase`, `session`,
//! `store`, `acoustic` and `runtime`. Only `store` (opt-in profile and static
//! fixtures) and fixture loading touch the file system, and only below
//! `%LOCALAPPDATA%\NORVAK\Vortek\calibration`. No module in this package
//! stores raw audio, logs content, or changes echo protection fields.

pub mod acoustic;
pub mod contract;
pub mod gates;
pub mod meter;
pub mod phrase;
pub mod runtime;
pub mod session;
pub mod store;

pub use acoustic::{presets as acoustic_presets, AcousticPreset, AcousticRun, AcousticStatus, Expected as AcousticExpected};
pub use contract::CalibrationProfile;
pub use runtime::{
    diff_rows, now_utc_ms, ActiveSource, ApplyTarget, CalibrationRuntime, CalibrationStatus,
    CurrentValues, ResetOutcome, ResetScope, StatusContext,
};
pub use session::{DeadlineEvent, Phase, ProposalInput, StepCommand, WizardSession};
