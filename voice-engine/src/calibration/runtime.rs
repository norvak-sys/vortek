//! V06C-EARLY: calibration controller (session + active profile + status).
//!
//! The runtime owns the wizard session, the stored/active profile and the
//! acoustic test run. The engine supplies live values and applies the returned
//! values to VAD/config; protection fields (echo mode, AEC switches, guard
//! dB, barge windows, PTT limits) are never part of any value set here.

use super::acoustic::{presets, AcousticPreset, AcousticRun, AcousticStatus};
use super::contract::{
    CalibrationProfile, GateResult, APPROVED_ADDED_PHRASES, CORRIDOR_DB, ECHO_MARGIN_MAX_DB,
    ECHO_MARGIN_MIN_DB, FLOOR_MAX_DB, FLOOR_MIN_DB, MAX_END_MAX_MS, MAX_SPEECH_MAX_MS,
    MAX_SPEECH_MIN_MS, NOISE_MARGIN_MAX_DB, NOISE_MARGIN_MIN_DB, PAUSE_MAX_MS, PAUSE_MIN_MS,
    POST_SPEECH_GUARD_MAX_MS, POST_SPEECH_GUARD_MIN_MS, PRE_ROLL_MAX_MS, PRE_ROLL_MIN_MS,
    SCHEMA_V1, SPEECH_END_MAX_MS, SPEECH_END_MIN_MS, SPEECH_START_MAX_MS, SPEECH_START_MIN_MS,
    THRESHOLD_MAX_DB, THRESHOLD_MIN_DB,
};
use super::gates::Feedback;
use super::meter::{LiveReading, NoiseSummary};
use super::session::{CalibError, Phase, WizardSession, SESSION_STEPS};
use super::store::{CalibrationStore, LoadOutcome, LoadSource};
use crate::error::{VoiceError, VoiceResult};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_utc_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Calibration-controlled engine values (the only values a profile touches).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CurrentValues {
    pub threshold_db: f32,
    pub noise_margin_db: f32,
    pub noise_floor_baseline_dbfs: f32,
    pub speech_start_ms: u32,
    pub pause_ms: u32,
    pub speech_end_ms: u32,
    pub max_speech_ms: u32,
    pub end_extension_ms: u32,
    pub max_end_ms: u32,
    pub pre_roll_ms: u32,
    pub echo_residual_margin_db: f32,
    pub post_speech_guard_ms: u32,
    pub use_standard_phrases: bool,
}

impl CurrentValues {
    /// Values used when a calibration value set is applied to the engine.
    pub fn from_profile(profile: &CalibrationProfile) -> Self {
        Self {
            threshold_db: profile.vad.threshold_db,
            noise_margin_db: profile.vad.noise_margin_db,
            noise_floor_baseline_dbfs: profile.vad.noise_floor_baseline_dbfs,
            speech_start_ms: profile.vad.speech_start_ms,
            pause_ms: profile.vad.pause_ms,
            speech_end_ms: profile.vad.speech_end_ms,
            max_speech_ms: profile.vad.max_speech_ms,
            end_extension_ms: profile.vad.end_extension_ms,
            max_end_ms: profile.vad.max_end_ms,
            pre_roll_ms: profile.pre_roll_ms,
            echo_residual_margin_db: profile.echo.residual_margin_db,
            post_speech_guard_ms: profile.echo.post_speech_guard_ms,
            use_standard_phrases: profile.phrases.use_standard,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActiveSource {
    Default,
    Session,
    Stored,
}

impl ActiveSource {
    pub fn id(&self) -> &'static str {
        match self {
            ActiveSource::Default => "default",
            ActiveSource::Session => "session",
            ActiveSource::Stored => "stored",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplyTarget {
    SessionOnly,
    SaveOptIn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResetScope {
    Session,
    Profile,
    All,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LastApply {
    pub target: ApplyTarget,
    pub at_utc_ms: u64,
    pub profile_id: String,
    pub pre_roll_restart_required: bool,
    /// Personal calibration steps adopted by the user.
    #[serde(default)]
    pub adopted_steps: Vec<String>,
    /// Steps that kept the unchanged standard values.
    #[serde(default)]
    pub skipped_steps: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CalibrationSummaryRow {
    pub step: String,
    pub label: String,
    /// adopted | warning | skipped | pending
    pub status: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResetOutcome {
    /// Values the engine must apply now (None = keep current engine values).
    pub values: Option<CurrentValues>,
    pub source: ActiveSource,
    pub profile_deleted: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProfileSummary {
    pub profile_id: String,
    pub updated_utc_ms: u64,
    pub microphone_hint: Option<String>,
    pub echo_measured: bool,
    pub threshold_db: f32,
    pub pre_roll_ms: u32,
}

impl ProfileSummary {
    pub fn from_profile(p: &CalibrationProfile) -> Self {
        Self {
            profile_id: p.profile_id.clone(),
            updated_utc_ms: p.updated_utc_ms,
            microphone_hint: p.microphone_hint.clone(),
            echo_measured: p.echo.measured,
            threshold_db: p.vad.threshold_db,
            pre_roll_ms: p.pre_roll_ms,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DiffRow {
    pub field: String,
    pub label: String,
    pub current: String,
    pub proposal: String,
    pub default: String,
    pub changed: bool,
}

fn fmt1(v: f32) -> String {
    format!("{v:.1}")
}

pub fn diff_rows(current: &CurrentValues, original: &CurrentValues, proposal: &CalibrationProfile) -> Vec<DiffRow> {
    let rows = vec![
        ("threshold_db", "VAD-Schwelle (dBFS)", fmt1(current.threshold_db), fmt1(proposal.vad.threshold_db), fmt1(original.threshold_db)),
        ("noise_margin_db", "Rauschabstand (dB)", fmt1(current.noise_margin_db), fmt1(proposal.vad.noise_margin_db), fmt1(original.noise_margin_db)),
        ("noise_floor_baseline_dbfs", "Grundrauschen Basis (dBFS)", fmt1(current.noise_floor_baseline_dbfs), fmt1(proposal.vad.noise_floor_baseline_dbfs), fmt1(original.noise_floor_baseline_dbfs)),
        ("speech_start_ms", "Sprachbeginn (ms)", current.speech_start_ms.to_string(), proposal.vad.speech_start_ms.to_string(), original.speech_start_ms.to_string()),
        ("pause_ms", "Pause (ms)", current.pause_ms.to_string(), proposal.vad.pause_ms.to_string(), original.pause_ms.to_string()),
        ("speech_end_ms", "Sprachende (ms)", current.speech_end_ms.to_string(), proposal.vad.speech_end_ms.to_string(), original.speech_end_ms.to_string()),
        ("max_speech_ms", "Max. Sprache (ms)", current.max_speech_ms.to_string(), proposal.vad.max_speech_ms.to_string(), original.max_speech_ms.to_string()),
        ("end_extension_ms", "Ende-Verlängerung (ms)", current.end_extension_ms.to_string(), proposal.vad.end_extension_ms.to_string(), original.end_extension_ms.to_string()),
        ("max_end_ms", "Max. Ende (ms)", current.max_end_ms.to_string(), proposal.vad.max_end_ms.to_string(), original.max_end_ms.to_string()),
        ("pre_roll_ms", "Pre-Roll (ms)", current.pre_roll_ms.to_string(), proposal.pre_roll_ms.to_string(), original.pre_roll_ms.to_string()),
        ("echo_residual_margin_db", "Echo-Reserve (dB)", fmt1(current.echo_residual_margin_db), fmt1(proposal.echo.residual_margin_db), fmt1(original.echo_residual_margin_db)),
        ("post_speech_guard_ms", "Post-Speech-Guard (ms)", current.post_speech_guard_ms.to_string(), proposal.echo.post_speech_guard_ms.to_string(), original.post_speech_guard_ms.to_string()),
        (
            "use_standard_phrases",
            "Standard-Stoppphrasen (ADR-04)",
            if current.use_standard_phrases { "an" } else { "aus" }.to_string(),
            if proposal.phrases.use_standard { "an" } else { "aus" }.to_string(),
            if original.use_standard_phrases { "an" } else { "aus" }.to_string(),
        ),
    ];
    rows.into_iter()
        .map(|(field, label, current, proposal, default)| DiffRow {
            field: field.to_string(),
            label: label.to_string(),
            changed: current != proposal || proposal != default,
            current,
            proposal,
            default,
        })
        .collect()
}

/// Live engine context for status serialization.
#[derive(Debug, Clone)]
pub struct StatusContext {
    pub engine_version: String,
    pub current: CurrentValues,
    pub aec_active: bool,
    pub can_start: bool,
    pub start_blocked_reason: Option<String>,
    pub drift: bool,
    pub drift_text: Option<String>,
    pub device_name: Option<String>,
    pub now_ms: u64,
}

/// V06C signal integrity & calibration diagnostics. Aggregated values only,
/// no audio samples and no raw recordings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct SignalIntegrity {
    pub run_id: String,
    pub p10_dbfs: f32,
    pub p50_dbfs: f32,
    pub p90_dbfs: f32,
    pub frames_at_floor: u32,
    pub active_frames: u32,
    pub active_ratio: f32,
    pub active_median_dbfs: f32,
    pub active_reference_valid: bool,
    pub active_p10_dbfs: f32,
    pub active_p90_dbfs: f32,
    pub silent_frames: u32,
    pub silent_ratio: f32,
    pub silent_ms: u32,
    pub longest_silent_ms: u32,
    pub near_silent_frames: u32,
    pub near_silent_ratio: f32,
    pub near_silent_ms: u32,
    pub pre_aec_p50_dbfs: f32,
    pub post_aec_p50_dbfs: f32,
    pub pre_post_delta_mean_db: f32,
    pub pre_post_delta_min_db: f32,
    pub pre_post_delta_max_db: f32,
    pub expected_frames: u32,
    pub received_frames: u32,
    pub missing_frames: u32,
    pub missing_ms: u32,
    pub zero_frames: u32,
    pub zero_ratio: f32,
    pub zero_ms: u32,
    pub quiet_frames: u32,
    pub quiet_ratio: f32,
    pub quiet_ms: u32,
    pub dropout_frames: u32,
    pub dropout_ratio: f32,
    pub dropout_ms: u32,
    pub longest_dropout_ms: u32,
    pub interruption_frames: u32,
    pub interruption_ratio: f32,
    pub interruption_ms: u32,
    pub longest_interruption_ms: u32,
    pub audio_errors: u32,
}

impl From<&NoiseSummary> for SignalIntegrity {
    fn from(n: &NoiseSummary) -> Self {
        Self {
            run_id: n.run_id.clone(),
            p10_dbfs: n.p10_dbfs,
            p50_dbfs: n.p50_dbfs,
            p90_dbfs: n.p90_dbfs,
            frames_at_floor: n.frames_at_floor,
            active_frames: n.active_frames,
            active_ratio: n.active_ratio,
            active_median_dbfs: n.active_median_dbfs,
            active_reference_valid: n.active_reference_valid,
            active_p10_dbfs: n.active_p10_dbfs,
            active_p90_dbfs: n.active_p90_dbfs,
            silent_frames: n.silent_frames,
            silent_ratio: n.silent_ratio,
            silent_ms: n.silent_ms,
            longest_silent_ms: n.longest_silent_ms,
            near_silent_frames: n.near_silent_frames,
            near_silent_ratio: n.near_silent_ratio,
            near_silent_ms: n.near_silent_ms,
            pre_aec_p50_dbfs: n.pre_aec_p50_dbfs,
            post_aec_p50_dbfs: n.post_aec_p50_dbfs,
            pre_post_delta_mean_db: n.pre_post_delta_mean_db,
            pre_post_delta_min_db: n.pre_post_delta_min_db,
            pre_post_delta_max_db: n.pre_post_delta_max_db,
            expected_frames: n.expected_frames,
            received_frames: n.received_frames,
            missing_frames: n.missing_frames,
            missing_ms: n.missing_ms,
            zero_frames: n.zero_frames,
            zero_ratio: n.zero_ratio,
            zero_ms: n.zero_ms,
            quiet_frames: n.quiet_frames,
            quiet_ratio: n.quiet_ratio,
            quiet_ms: n.quiet_ms,
            dropout_frames: n.dropout_frames,
            dropout_ratio: n.dropout_ratio,
            dropout_ms: n.dropout_ms,
            longest_dropout_ms: n.longest_dropout_ms,
            interruption_frames: n.interruption_frames,
            interruption_ratio: n.interruption_ratio,
            interruption_ms: n.interruption_ms,
            longest_interruption_ms: n.longest_interruption_ms,
            audio_errors: n.audio_errors,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationStatus {
    pub schema: String,
    pub phase: String,
    pub status: String,
    pub status_text: String,
    pub session_active: bool,
    pub step: String,
    pub step_index: u32,
    pub total_steps: u32,
    pub steps: Vec<String>,
    pub measuring: bool,
    pub duration_target_ms: u32,
    pub measure_remaining_ms: u32,
    /// Visible hint while the adaptive noise measurement is extended.
    pub measure_note: Option<String>,
    /// Experimental noise classification: stable | limited | unsuitable.
    pub noise_class: Option<String>,
    pub noise_extended: bool,
    pub noise_warning: bool,
    /// True while a limited measurement waits for explicit user confirmation.
    pub noise_warning_available: bool,
    /// Unique id of the current/last measurement run (status, gates, logs).
    pub measure_run_id: Option<String>,
    /// Frame-level percentiles of the last completed noise measurement.
    pub noise_p10_dbfs: Option<f32>,
    pub noise_p50_dbfs: Option<f32>,
    pub noise_p90_dbfs: Option<f32>,
    /// Aggregated pre/post-AEC levels, dropouts and audio errors of the last run.
    pub signal_integrity: Option<SignalIntegrity>,
    pub save_opt_in: bool,
    pub use_standard_phrases: bool,
    /// Optional path: continue with unchanged standard values.
    pub continue_standard_available: bool,
    /// True when review was reached through the standard path.
    pub standard_path: bool,
    /// Steps skipped by the user (standard values stay unchanged).
    pub skipped_steps: Vec<String>,
    /// Personal steps adopted at review/apply.
    pub adopted_steps: Vec<String>,
    /// Understandable summary of adopted, skipped and pending settings.
    pub summary: Vec<CalibrationSummaryRow>,
    pub can_start: bool,
    pub start_blocked_reason: Option<String>,
    pub aec_active: bool,
    pub echo_skipped: bool,
    pub device_name: Option<String>,
    pub gates: Vec<GateResult>,
    pub feedback: Vec<Feedback>,
    pub step_passed: bool,
    pub live: Option<LiveReading>,
    pub proposal: Option<CalibrationProfile>,
    pub diff: Vec<DiffRow>,
    pub profile_saved: bool,
    pub profile_stored: Option<ProfileSummary>,
    pub active_profile: Option<ProfileSummary>,
    pub stored_warning: Option<String>,
    pub drift: bool,
    pub drift_text: Option<String>,
    pub pre_roll_needs_restart: bool,
    pub pre_roll_hint: Option<String>,
    pub last_apply: Option<LastApply>,
    pub reset_message: Option<String>,
    pub error: Option<CalibError>,
    pub acoustic: AcousticStatus,
    pub presets: Vec<AcousticPreset>,
    pub fixtures: Vec<String>,
    pub echo_mode: String,
    pub disclaimer: String,
}

pub const DISCLAIMER: &str =
    "Kalibrierung ist eine Komfort- und Qualitätsfunktion, keine Authentisierung.";

impl Default for CalibrationStatus {
    fn default() -> Self {
        Self {
            schema: SCHEMA_V1.to_string(),
            phase: "idle".to_string(),
            status: "default".to_string(),
            status_text: "Standard aktiv".to_string(),
            session_active: false,
            step: "idle".to_string(),
            step_index: 0,
            total_steps: SESSION_STEPS.len() as u32,
            steps: SESSION_STEPS.iter().map(|s| s.to_string()).collect(),
            measuring: false,
            duration_target_ms: 0,
            measure_remaining_ms: 0,
            measure_note: None,
            measure_run_id: None,
            noise_class: None,
            noise_extended: false,
            noise_warning: false,
            noise_warning_available: false,
            noise_p10_dbfs: None,
            noise_p50_dbfs: None,
            noise_p90_dbfs: None,
            signal_integrity: None,
            save_opt_in: false,
            use_standard_phrases: true,
            continue_standard_available: false,
            standard_path: false,
            skipped_steps: Vec::new(),
            adopted_steps: Vec::new(),
            summary: Vec::new(),
            can_start: true,
            start_blocked_reason: None,
            aec_active: false,
            echo_skipped: false,
            device_name: None,
            gates: Vec::new(),
            feedback: Vec::new(),
            step_passed: false,
            live: None,
            proposal: None,
            diff: Vec::new(),
            profile_saved: false,
            profile_stored: None,
            active_profile: None,
            stored_warning: None,
            drift: false,
            drift_text: None,
            pre_roll_needs_restart: false,
            pre_roll_hint: None,
            last_apply: None,
            reset_message: None,
            error: None,
            acoustic: AcousticStatus::idle(false),
            presets: presets(),
            fixtures: Vec::new(),
            echo_mode: String::new(),
            disclaimer: DISCLAIMER.to_string(),
        }
    }
}

pub struct CalibrationRuntime {
    store: Option<CalibrationStore>,
    pub session: Option<WizardSession>,
    pub stored: Option<CalibrationProfile>,
    pub stored_warning: Option<String>,
    pub active_source: ActiveSource,
    pub active_profile: Option<CalibrationProfile>,
    pub original: CurrentValues,
    /// Pre-Roll value the HF04 capture rings were built with.
    pub rings_pre_roll_ms: u32,
    pub pre_roll_needs_restart: bool,
    pub last_apply: Option<LastApply>,
    pub last_reset: Option<String>,
    pub use_standard_phrases: bool,
    pub started_utc_ms: u64,
    pub acoustic: Option<AcousticRun>,
    pub echo_mode: String,
}

fn calibration_summary(
    session: &WizardSession,
    original: &CurrentValues,
    last_apply: Option<&LastApply>,
) -> (Vec<String>, Vec<String>, Vec<CalibrationSummaryRow>) {
    let finalized = matches!(session.phase, Phase::Applying | Phase::Applied) && last_apply.is_some();
    let skipped: Vec<String> = if finalized {
        last_apply.map(|l| l.skipped_steps.clone()).unwrap_or_default()
    } else {
        let mut out = session.skipped_steps.clone();
        let order = ["noise_floor", "speech_level", "tempo", "echo_check"];
        for step in order {
            let missing = match step {
                "noise_floor" => session.noise.is_none(),
                "speech_level" => session.speech.is_none(),
                "tempo" => session.tempo.is_none(),
                _ => !session.echo_measured,
            };
            if missing && session.phase.step_index() >= 7 && !out.iter().any(|s| s == step) {
                out.push(step.to_string());
            }
        }
        out
    };
    let is_skipped = |step: &str| skipped.iter().any(|s| s == step);
    let adopted: Vec<String> = if finalized {
        last_apply.map(|l| l.adopted_steps.clone()).unwrap_or_default()
    } else {
        ["noise_floor", "speech_level", "tempo", "echo_check", "phrases"]
            .iter()
            .filter(|step| {
                let measured = match **step {
                    "noise_floor" => session.noise.is_some(),
                    "speech_level" => session.speech.is_some(),
                    "tempo" => session.tempo.is_some(),
                    "echo_check" => session.echo_measured,
                    _ => !is_skipped("phrase_review"),
                };
                measured && !is_skipped(step)
            })
            .map(|s| s.to_string())
            .collect()
    };
    let rows_spec = [
        ("noise_floor", "Grundrauschen", 2, format!("Standard: Schwelle {:.1} dBFS, Abstand {:.1} dB, Basis {:.1} dBFS", original.threshold_db, original.noise_margin_db, original.noise_floor_baseline_dbfs)),
        ("speech_level", "Sprachpegel", 3, format!("Standard: Sprachbeginn {} ms", original.speech_start_ms)),
        ("tempo", "Sprechtempo", 4, format!("Standard: Pause {} ms, Sprachende {} ms, Nachlauf {} ms", original.pause_ms, original.speech_end_ms, original.end_extension_ms)),
        ("echo_check", "Echo-Prüfung", 6, format!("Standard: Echo-Reserve {:.1} dB, Post-Speech-Guard {} ms", original.echo_residual_margin_db, original.post_speech_guard_ms)),
        ("phrases", "Stoppphrasen", 5, if original.use_standard_phrases { "Standard-Stoppphrasen (ADR-04) an".to_string() } else { "Standard-Stoppphrasen (ADR-04) aus".to_string() }),
    ];
    let mut summary = Vec::new();
    for (step, label, index, standard_text) in rows_spec {
        let phase_reached = session.phase.step_index() > index || matches!(session.phase, Phase::Review | Phase::Applying | Phase::Applied | Phase::GateEvaluation | Phase::Failed) || finalized;
        let (status, text) = if adopted.iter().any(|s| s == step) {
            if step == "noise_floor" && session.noise_warning {
                ("warning".to_string(), "Mit Hinweis fortgesetzt (eingeschränkt geeignet) – persönlich übernommen.".to_string())
            } else {
                ("adopted".to_string(), "Persönlich übernommen aus deiner Messung.".to_string())
            }
        } else if is_skipped(step) || (matches!(session.phase, Phase::Review | Phase::Applying | Phase::Applied | Phase::GateEvaluation) && step != "phrases") {
            ("skipped".to_string(), format!("Übersprungen – bestehende Standardwerte beibehalten. {standard_text}"))
        } else if step == "phrases" && !is_skipped("phrase_review") {
            ("adopted".to_string(), "Stoppphrasen-Auswahl aus der Sitzung übernommen.".to_string())
        } else if phase_reached {
            ("skipped".to_string(), format!("Übersprungen – bestehende Standardwerte beibehalten. {standard_text}"))
        } else {
            ("pending".to_string(), format!("Noch offen. {standard_text}"))
        };
        summary.push(CalibrationSummaryRow { step: step.to_string(), label: label.to_string(), status, text });
    }
    (adopted, skipped, summary)
}

impl CalibrationRuntime {
    /// Engine startup: loads the store (no writes), sets safe defaults.
    pub fn load_startup(original: CurrentValues, rings_pre_roll_ms: u32, echo_mode: &str) -> (Self, LoadOutcome) {
        let now = now_utc_ms();
        let store = CalibrationStore::default_store().ok();
        let mut rt = Self {
            store,
            session: None,
            stored: None,
            stored_warning: None,
            active_source: ActiveSource::Default,
            active_profile: None,
            original: original.clone(),
            rings_pre_roll_ms,
            pre_roll_needs_restart: false,
            last_apply: None,
            last_reset: None,
            use_standard_phrases: true,
            started_utc_ms: now,
            acoustic: None,
            echo_mode: echo_mode.to_string(),
        };
        let outcome = match &rt.store {
            Some(store) => store.load(),
            None => LoadOutcome {
                profile: None,
                source: LoadSource::None,
                warning_code: Some("calib_store_unavailable".to_string()),
                warning: Some("Kalibrierordner ist nicht verfuegbar; Standardwerte aktiv.".to_string()),
            },
        };
        if let Some(profile) = outcome.profile.clone() {
            rt.stored = Some(profile.clone());
            rt.active_profile = Some(profile.clone());
            rt.active_source = ActiveSource::Stored;
            rt.use_standard_phrases = profile.phrases.use_standard;
        }
        if let Some(warning) = &outcome.warning {
            rt.stored_warning = Some(match outcome.source {
                LoadSource::LastGood => format!(
                    "Gespeichertes Profil war beschaedigt ({warning}); letzte gueltige Kalibrierung wurde geladen. Bitte neu kalibrieren."
                ),
                _ => format!("Kalibrierung unsicher: {warning}"),
            });
        }
        (rt, outcome)
    }

    pub fn fixture_dir(&self) -> Option<PathBuf> {
        self.store.as_ref().map(|s| s.fixtures_dir())
    }

    pub fn fixture_ids(&self) -> Vec<String> {
        let Some(dir) = self.fixture_dir() else {
            return Vec::new();
        };
        let mut ids = Vec::new();
        for preset in presets() {
            if dir.join(format!("{}.wav", preset.id)).is_file() {
                ids.push(preset.id);
            }
        }
        ids
    }

    pub fn fixture_path(&self, id: &str) -> Option<PathBuf> {
        let path = self.fixture_dir()?.join(format!("{id}.wav"));
        path.is_file().then_some(path)
    }

    pub fn note_rings_pre_roll(&mut self, ms: u32) {
        self.rings_pre_roll_ms = ms;
        self.update_pre_roll_flag(ms);
    }

    pub fn update_pre_roll_flag(&mut self, applied_pre_roll_ms: u32) {
        self.pre_roll_needs_restart = applied_pre_roll_ms != self.rings_pre_roll_ms;
    }

    pub fn start_session(
        &mut self,
        consent: bool,
        save_opt_in: bool,
        use_standard_phrases: Option<bool>,
        aec_active: bool,
        device_fingerprint: &str,
        device_name: Option<String>,
        now_ms: u64,
    ) -> VoiceResult<()> {
        if !consent {
            return Err(VoiceError::new(
                "calib_consent_required",
                "Kalibrierung startet nur mit ausdruecklicher Einwilligung",
            ));
        }
        if !aec_active {
            return Err(VoiceError::new(
                "calib_aec_inactive",
                "Kalibrierung ist nur mit aktivem AEC moeglich. Bitte Echo-Schutz nicht deaktivieren.",
            ));
        }
        if self.session.as_ref().map(|s| s.phase.is_active()).unwrap_or(false) {
            return Err(VoiceError::new(
                "calib_session_active",
                "Es laeuft bereits eine Kalibrierungssitzung",
            ));
        }
        let mut session = WizardSession::new(
            now_ms,
            save_opt_in,
            use_standard_phrases.unwrap_or(true),
            device_fingerprint,
            None,
            None,
        );
        if let Some(name) = device_name {
            let hint = sanitize_device_hint(&name);
            let _ = &hint;
        }
        session.standard_noise_floor_dbfs = self.original.noise_floor_baseline_dbfs;
        session.last_activity_ms = now_ms;
        self.session = Some(session);
        self.last_reset = None;
        Ok(())
    }

    pub fn session_mut(&mut self) -> VoiceResult<&mut WizardSession> {
        self.session
            .as_mut()
            .ok_or_else(|| VoiceError::new("calib_no_session", "Keine Kalibrierungssitzung vorhanden"))
    }

    /// DELETE session: abort and drop the wizard. Engine values stay as they are.
    pub fn discard_session(&mut self, now_ms: u64) {
        if let Some(session) = self.session.as_mut() {
            if session.phase.is_active() {
                session.abort(now_ms);
            }
        }
        self.session = None;
    }

    pub fn close_session(&mut self) {
        if let Some(session) = self.session.as_mut() {
            session.close();
        }
        if self
            .session
            .as_ref()
            .map(|s| s.phase == Phase::Idle)
            .unwrap_or(false)
        {
            self.session = None;
        }
    }

    /// Save (if requested) and mark a reviewed proposal as applied.
    /// `adopt_steps` selects which personal steps are taken over; all other
    /// steps keep the unchanged standard values. Returns the effective values
    /// to push into the engine. On error the old settings stay active.
    pub fn commit_apply(
        &mut self,
        target: ApplyTarget,
        adopt_steps: Option<&[String]>,
        now_ms: u64,
    ) -> VoiceResult<(CalibrationProfile, CurrentValues)> {
        let session = self.session.as_ref().ok_or_else(|| {
            VoiceError::new("calib_no_session", "Keine Kalibrierungssitzung vorhanden")
        })?;
        if session.phase != Phase::Review {
            return Err(VoiceError::new("calib_invalid_phase", "Uebernahme nur in der Pruefung moeglich"));
        }
        let mut profile = session.proposal.clone().ok_or_else(|| {
            VoiceError::new("calib_no_proposal", "Kein gueltiger Kalibriervorschlag vorhanden")
        })?;
        profile.validate()?;
        let allowed = ["noise_floor", "speech_level", "tempo", "echo_check", "phrases"];
        let mut adopted: Vec<String> = match adopt_steps {
            Some(list) => {
                for step in list {
                    if !allowed.iter().any(|a| a == step) {
                        return Err(VoiceError::new(
                            "calib_invalid_adopt_step",
                            format!("Unbekannter Kalibrierungsschritt '{step}'"),
                        ));
                    }
                }
                allowed
                    .iter()
                    .filter(|a| list.iter().any(|s| s == *a))
                    .map(|a| a.to_string())
                    .collect()
            }
            None => allowed
                .iter()
                .filter(|a| {
                    let a = **a;
                    let measured = match a {
                        "noise_floor" => session.noise.is_some(),
                        "speech_level" => session.speech.is_some(),
                        "tempo" => session.tempo.is_some(),
                        "echo_check" => session.echo_measured,
                        _ => !session.skipped_steps.iter().any(|s| s == "phrase_review"),
                    };
                    measured && !session.skipped_steps.iter().any(|s| s == a)
                })
                .map(|a| a.to_string())
                .collect(),
        };
        adopted.sort_by_key(|s| allowed.iter().position(|a| a == s).unwrap_or(99));
        let skipped: Vec<String> = allowed
            .iter()
            .filter(|a| !adopted.iter().any(|s| s == *a))
            .map(|a| a.to_string())
            .collect();
        let std = &self.original;
        if !adopted.iter().any(|s| s == "noise_floor") {
            profile.vad.threshold_db = std.threshold_db;
            profile.vad.baseline_threshold_dbfs = std.threshold_db;
            profile.vad.noise_margin_db = std.noise_margin_db;
            profile.vad.noise_floor_baseline_dbfs = std.noise_floor_baseline_dbfs;
            profile.measurements.noise_floor_dbfs = std.noise_floor_baseline_dbfs;
        }
        if !adopted.iter().any(|s| s == "speech_level") {
            profile.vad.speech_start_ms = std.speech_start_ms;
            profile.measurements.speech_level_dbfs = 0.0;
            profile.measurements.snr_db = 0.0;
            profile.measurements.speech_ratio = 0.0;
            profile.measurements.clipping_ratio = 0.0;
        }
        if !adopted.iter().any(|s| s == "tempo") {
            profile.vad.pause_ms = std.pause_ms;
            profile.vad.speech_end_ms = std.speech_end_ms;
            profile.vad.end_extension_ms = std.end_extension_ms;
            profile.vad.max_end_ms = std.max_end_ms;
            profile.measurements.syllables_per_second = 0.0;
            profile.measurements.pause_p50_ms = 0;
            profile.measurements.pause_p90_ms = 0;
        }
        if !adopted.iter().any(|s| s == "echo_check") {
            profile.echo.measured = false;
            profile.echo.residual_margin_db = std.echo_residual_margin_db;
            profile.echo.post_speech_guard_ms = std.post_speech_guard_ms;
        }
        if !adopted.iter().any(|s| s == "phrases") {
            profile.phrases.use_standard = std.use_standard_phrases;
            profile.phrases.added = if std.use_standard_phrases {
                APPROVED_ADDED_PHRASES.iter().map(|s| s.to_string()).collect()
            } else {
                Vec::new()
            };
        }
        // Recompute baseline and gate consistency of the effective profile.
        profile.vad.baseline_threshold_dbfs = profile.vad.threshold_db;
        profile.vad.threshold_corridor_db = CORRIDOR_DB;
        profile.vad.noise_floor_corridor_db = CORRIDOR_DB;
        profile.phrases.standard_version = 1;
        profile.validate()?;
        let save_opt_in = session.save_opt_in;
        if target == ApplyTarget::SaveOptIn {
            if !save_opt_in {
                return Err(VoiceError::new(
                    "calib_persist_not_opted_in",
                    "Speichern erfordert die Opt-in-Checkbox; bitte nur fuer die Sitzung uebernehmen oder neu starten.",
                ));
            }
            let store = self.store.as_ref().ok_or_else(|| {
                VoiceError::new("calib_store_unavailable", "Kalibrierordner ist nicht verfuegbar")
            })?;
            store.save(&profile)?;
            self.stored = Some(profile.clone());
            self.stored_warning = None;
            self.active_source = ActiveSource::Stored;
        } else {
            self.active_source = ActiveSource::Session;
        }
        let values = CurrentValues::from_profile(&profile);
        self.active_profile = Some(profile.clone());
        self.use_standard_phrases = profile.phrases.use_standard;
        self.last_apply = Some(LastApply {
            target,
            at_utc_ms: now_ms,
            profile_id: profile.profile_id.clone(),
            pre_roll_restart_required: false,
            adopted_steps: adopted.clone(),
            skipped_steps: skipped.clone(),
        });
        if let Some(session) = self.session.as_mut() {
            session.mark_applying()?;
            session.mark_applied(now_ms);
            session.skipped_steps = skipped;
        }
        Ok((profile, values))
    }

    /// Called by the engine after the values were applied to its live state.
    pub fn finish_apply(&mut self, applied_pre_roll_ms: u32) {
        self.update_pre_roll_flag(applied_pre_roll_ms);
        if let Some(last) = self.last_apply.as_mut() {
            last.pre_roll_restart_required = self.pre_roll_needs_restart;
        }
    }

    /// Reset session / profile / all with explicit confirmation for deletions.
    pub fn reset(&mut self, scope: ResetScope, confirm: bool, now_ms: u64) -> VoiceResult<ResetOutcome> {
        match scope {
            ResetScope::Session => {
                let session_active = self
                    .session
                    .as_ref()
                    .map(|s| s.phase.is_active() || s.phase == Phase::Applied)
                    .unwrap_or(false);
                if let Some(session) = self.session.as_mut() {
                    if session.phase.is_active() {
                        session.abort(now_ms);
                    }
                }
                self.session = None;
                self.last_apply = None;
                let (values, source, msg) = if self.active_source == ActiveSource::Session {
                    if let Some(stored) = self.stored.clone() {
                        (
                            Some(CurrentValues::from_profile(&stored)),
                            ActiveSource::Stored,
                            "Sitzungskalibrierung verworfen; gespeichertes Profil ist wieder aktiv.".to_string(),
                        )
                    } else {
                        (
                            Some(self.original.clone()),
                            ActiveSource::Default,
                            "Sitzungskalibrierung verworfen; Standardwerte sind wieder aktiv.".to_string(),
                        )
                    }
                } else if session_active {
                    (
                        None,
                        self.active_source,
                        "Sitzung verworfen; aktive Einstellungen bleiben unveraendert.".to_string(),
                    )
                } else {
                    (None, self.active_source, "Keine Sitzungskalibrierung aktiv.".to_string())
                };
                if values.is_some() {
                    self.active_source = source;
                    self.active_profile = if source == ActiveSource::Stored { self.stored.clone() } else { None };
                    self.use_standard_phrases = if source == ActiveSource::Stored {
                        self.stored.as_ref().map(|p| p.phrases.use_standard).unwrap_or(true)
                    } else {
                        true
                    };
                }
                self.last_reset = Some(msg.clone());
                Ok(ResetOutcome { values, source, profile_deleted: false, message: msg })
            }
            ResetScope::Profile => {
                if !confirm {
                    return Err(VoiceError::new(
                        "calib_confirm_required",
                        "Profil-Loeschung braucht eine ausdrueckliche Bestaetigung",
                    ));
                }
                if self.session.as_ref().map(|s| s.phase.is_active()).unwrap_or(false) {
                    return Err(VoiceError::new(
                        "calib_session_active",
                        "Bitte laufende Kalibrierung zuerst abbrechen",
                    ));
                }
                let deleted = match &self.store {
                    Some(store) => store.delete_profile()?,
                    None => false,
                };
                self.stored = None;
                self.stored_warning = None;
                let (values, source) = if self.active_source == ActiveSource::Stored {
                    (Some(self.original.clone()), ActiveSource::Default)
                } else {
                    (None, self.active_source)
                };
                if source == ActiveSource::Default {
                    self.active_profile = None;
                    self.use_standard_phrases = true;
                }
                let msg = if deleted {
                    "Gespeichertes Kalibrierprofil geloescht.".to_string()
                } else {
                    "Es war kein Kalibrierprofil gespeichert.".to_string()
                };
                self.last_reset = Some(msg.clone());
                Ok(ResetOutcome { values, source, profile_deleted: deleted, message: msg })
            }
            ResetScope::All => {
                if !confirm {
                    return Err(VoiceError::new(
                        "calib_confirm_required",
                        "Zuruecksetzen auf Standard braucht eine ausdrueckliche Bestaetigung",
                    ));
                }
                if let Some(session) = self.session.as_mut() {
                    if session.phase.is_active() {
                        session.abort(now_ms);
                    }
                }
                self.session = None;
                let deleted = match &self.store {
                    Some(store) => store.delete_profile()?,
                    None => false,
                };
                self.stored = None;
                self.stored_warning = None;
                self.active_source = ActiveSource::Default;
                self.active_profile = None;
                self.last_apply = None;
                self.use_standard_phrases = true;
                let msg = "Alles auf Standard zurueckgesetzt; gespeichertes Profil geloescht.".to_string();
                self.last_reset = Some(msg.clone());
                Ok(ResetOutcome {
                    values: Some(self.original.clone()),
                    source: ActiveSource::Default,
                    profile_deleted: deleted,
                    message: msg,
                })
            }
        }
    }

    pub fn status(&self, ctx: &StatusContext) -> CalibrationStatus {
        let session = self.session.as_ref();
        let phase = session.map(|s| s.phase).unwrap_or(Phase::Idle);
        let status_code = if self.stored_warning.is_some() || ctx.drift {
            "unsafe"
        } else {
            self.active_source.id()
        };
        let status_text = match status_code {
            "unsafe" => "Kalibrierung unsicher – bitte neu kalibrieren",
            "stored" => "Gespeichertes Profil aktiv",
            "session" => "Sitzung aktiv",
            _ => "Standard aktiv",
        };
        let last_eval = session.and_then(|s| s.last_eval.clone());
        let gates = match session {
            Some(s) if s.phase == Phase::Review || matches!(s.phase, Phase::Applying | Phase::Applied) => s.gates.clone(),
            Some(_) => last_eval.as_ref().map(|e| e.gates.clone()).unwrap_or_default(),
            None => self
                .active_profile
                .as_ref()
                .map(|p| p.quality_gate.gates.clone())
                .unwrap_or_default(),
        };
        let feedback = last_eval.as_ref().map(|e| e.feedback.clone()).unwrap_or_default();
        let step = session
            .map(|s| s.phase.id().to_string())
            .unwrap_or_else(|| "idle".to_string());
        let proposal = session.and_then(|s| s.proposal.clone());
        let diff = proposal
            .as_ref()
            .map(|p| diff_rows(&ctx.current, &self.original, p))
            .unwrap_or_default();
        let (measuring, duration_target_ms, measure_remaining_ms, step_passed, echo_skipped, save_opt_in, use_std_from_session, live, error) =
            match session {
                Some(s) => {
                    let remaining = if s.measuring {
                        s.measure_deadline_ms
                            .map(|d| d.saturating_sub(ctx.now_ms).min(u32::MAX as u64) as u32)
                            .unwrap_or(0)
                    } else {
                        0
                    };
                    (
                        s.measuring,
                        s.step_duration_target_ms,
                        remaining,
                        s.step_passed,
                        s.echo_skipped,
                        s.save_opt_in,
                        Some(s.use_standard_phrases),
                        s.live(),
                        s.error.clone(),
                    )
                }
                None => (false, 0, 0, false, false, false, None, None, None),
            };
        let measure_note = session.and_then(|s| {
            (s.measuring && s.phase == Phase::NoiseFloor && s.noise_extended).then(|| {
                "Statistisch auffällige, technisch brauchbare Messung – die Messdauer wird automatisch von 3 auf 6 s verlängert. Bitte still bleiben.".to_string()
            })
        });
        let noise_class = session.and_then(|s| s.noise_class.map(|c| c.id().to_string()));
        let noise_extended = session.map(|s| s.noise_extended).unwrap_or(false);
        let noise_warning = session.map(|s| s.noise_warning).unwrap_or(false);
        let noise_warning_available = session
            .map(|s| s.phase == Phase::NoiseFloor && !s.measuring && s.noise_limited_summary.is_some())
            .unwrap_or(false);
        let noise_summary = session.and_then(|s| s.last_noise_summary.as_ref());
        let measure_run_id = session.and_then(|s| {
            s.measure_run_id
                .clone()
                .or_else(|| s.last_noise_summary.as_ref().map(|n| n.run_id.clone()))
                .filter(|id| !id.is_empty())
        });
        let noise_p10_dbfs = noise_summary.map(|n| n.p10_dbfs);
        let noise_p50_dbfs = noise_summary.map(|n| n.p50_dbfs);
        let noise_p90_dbfs = noise_summary.map(|n| n.p90_dbfs);
        let signal_integrity = noise_summary.map(SignalIntegrity::from);
        let acoustic = self
            .acoustic
            .as_ref()
            .map(|r| r.status.clone())
            .unwrap_or_else(|| AcousticStatus::idle(false));
        let (adopted_steps, skipped_steps, summary) = match session {
            Some(s) => calibration_summary(s, &self.original, self.last_apply.as_ref()),
            None => {
                let skipped = self.last_apply.as_ref().map(|l| l.skipped_steps.clone()).unwrap_or_default();
                let adopted = self.last_apply.as_ref().map(|l| l.adopted_steps.clone()).unwrap_or_default();
                let mut rows = Vec::new();
                if self.last_apply.is_some() {
                    for (step, label) in [("noise_floor", "Grundrauschen"), ("speech_level", "Sprachpegel"), ("tempo", "Sprechtempo"), ("echo_check", "Echo-Prüfung"), ("phrases", "Stoppphrasen")] {
                        let is_adopted = adopted.iter().any(|s| s == step);
                        rows.push(CalibrationSummaryRow {
                            step: step.to_string(),
                            label: label.to_string(),
                            status: if is_adopted { "adopted" } else { "skipped" }.to_string(),
                            text: if is_adopted { "Persönlich übernommen.".to_string() } else { "Standardwert beibehalten.".to_string() },
                        });
                    }
                }
                (adopted, skipped, rows)
            }
        };
        CalibrationStatus {
            schema: SCHEMA_V1.to_string(),
            phase: phase.id().to_string(),
            status: status_code.to_string(),
            status_text: status_text.to_string(),
            session_active: phase.is_active(),
            step,
            step_index: phase.step_index(),
            total_steps: SESSION_STEPS.len() as u32,
            steps: SESSION_STEPS.iter().map(|s| s.to_string()).collect(),
            measuring,
            duration_target_ms,
            measure_remaining_ms,
            measure_note,
            measure_run_id,
            noise_class,
            noise_extended,
            noise_warning,
            noise_warning_available,
            noise_p10_dbfs,
            noise_p50_dbfs,
            noise_p90_dbfs,
            signal_integrity,
            save_opt_in,
            use_standard_phrases: use_std_from_session.unwrap_or(self.use_standard_phrases),
            continue_standard_available: phase.is_active() && !matches!(phase, Phase::Applying | Phase::Applied),
            standard_path: session.map(|s| s.standard_path).unwrap_or(false),
            skipped_steps,
            adopted_steps,
            summary,
            can_start: ctx.can_start && !phase.is_active(),
            start_blocked_reason: if phase.is_active() {
                Some("Kalibrierung laeuft bereits.".to_string())
            } else {
                ctx.start_blocked_reason.clone()
            },
            aec_active: ctx.aec_active,
            echo_skipped,
            device_name: ctx.device_name.clone(),
            gates,
            feedback,
            step_passed,
            live,
            proposal,
            diff,
            profile_saved: self.stored.is_some(),
            profile_stored: self.stored.as_ref().map(ProfileSummary::from_profile),
            active_profile: self.active_profile.as_ref().map(ProfileSummary::from_profile),
            stored_warning: self.stored_warning.clone(),
            drift: ctx.drift,
            drift_text: ctx.drift_text.clone(),
            pre_roll_needs_restart: self.pre_roll_needs_restart,
            pre_roll_hint: self
                .pre_roll_needs_restart
                .then(|| "Eine geänderte Pre-Roll-Länge wird nach einem Neustart der Sprach-Engine wirksam.".to_string()),
            last_apply: self.last_apply.clone(),
            reset_message: self.last_reset.clone(),
            error,
            acoustic,
            presets: presets(),
            fixtures: self.fixture_ids(),
            echo_mode: self.echo_mode.clone(),
            disclaimer: DISCLAIMER.to_string(),
        }
    }
}

/// Reduce a device name to a safe display hint (no paths, max 80 chars).
pub fn sanitize_device_hint(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| !matches!(c, '/' | '\\' | '\r' | '\n' | '\t'))
        .collect();
    cleaned.trim().chars().take(80).collect()
}

/// Load a pre-computed 16 kHz mono WAV fixture into f32 samples.
/// Read-only: fixtures are static test assets, never microphone recordings.
pub fn load_fixture_wav(path: &Path) -> VoiceResult<Vec<f32>> {
    let mut reader = hound::WavReader::open(path)
        .map_err(|_| VoiceError::new("calib_fixture_invalid", "Vorberechnetes Audio ist nicht lesbar"))?;
    let spec = reader.spec();
    if spec.channels != 1 {
        return Err(VoiceError::new("calib_fixture_invalid", "Vorberechnetes Audio muss Mono sein"));
    }
    let samples: Vec<f32> = match (spec.sample_format, spec.bits_per_sample) {
        (hound::SampleFormat::Float, _) => reader
            .samples::<f32>()
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| VoiceError::new("calib_fixture_invalid", "Vorberechnetes Audio ist beschaedigt"))?,
        (hound::SampleFormat::Int, bits) => {
            let scale = (1i64 << (bits.saturating_sub(1)).min(31)) as f32;
            reader
                .samples::<i32>()
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| VoiceError::new("calib_fixture_invalid", "Vorberechnetes Audio ist beschaedigt"))?
                .into_iter()
                .map(|s| s as f32 / scale)
                .collect()
        }
    };
    if spec.sample_rate == 16_000 {
        return Ok(samples);
    }
    if spec.sample_rate == 0 {
        return Err(VoiceError::new("calib_fixture_invalid", "Vorberechnetes Audio hat keine Abtastrate"));
    }
    // Linear resample to 16 kHz (fixtures are short test phrases).
    let ratio = spec.sample_rate as f64 / 16_000.0;
    let out_len = (samples.len() as f64 / ratio).floor() as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = i as f64 * ratio;
        let idx = pos.floor() as usize;
        let frac = (pos - idx as f64) as f32;
        let a = samples.get(idx).copied().unwrap_or(0.0);
        let b = samples.get(idx + 1).copied().unwrap_or(a);
        out.push(a + (b - a) * frac);
    }
    Ok(out)
}

/// Compile-time sanity for the constants used in status/diff (keeps imports honest).
pub fn corridor_snapshot() -> [(f32, f32); 6] {
    [
        (THRESHOLD_MIN_DB, THRESHOLD_MAX_DB),
        (NOISE_MARGIN_MIN_DB, NOISE_MARGIN_MAX_DB),
        (FLOOR_MIN_DB, FLOOR_MAX_DB),
        (ECHO_MARGIN_MIN_DB, ECHO_MARGIN_MAX_DB),
        (PRE_ROLL_MIN_MS as f32, PRE_ROLL_MAX_MS as f32),
        (SPEECH_START_MIN_MS as f32, SPEECH_START_MAX_MS as f32),
    ]
}

/// Keeps the remaining corridor constants referenced for documentation tests.
pub fn corridor_limits_ms() -> [u32; 12] {
    [
        SPEECH_END_MIN_MS,
        SPEECH_END_MAX_MS,
        PAUSE_MIN_MS,
        PAUSE_MAX_MS,
        MAX_SPEECH_MIN_MS,
        MAX_SPEECH_MAX_MS,
        MAX_END_MAX_MS,
        POST_SPEECH_GUARD_MIN_MS,
        POST_SPEECH_GUARD_MAX_MS,
        PRE_ROLL_MIN_MS,
        PRE_ROLL_MAX_MS,
        CORRIDOR_DB as u32,
    ]
}

pub fn standard_phrases_added() -> &'static [&'static str] {
    APPROVED_ADDED_PHRASES
}
