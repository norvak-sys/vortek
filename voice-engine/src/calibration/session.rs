//! V06C-EARLY: wizard state machine (RAM only).
//!
//! The session never touches the file system, audio devices or the network.
//! It owns the short-lived meter for the current step; raw frames are reduced
//! to statistics immediately and never stored. See Freeze ABSCHNITT 6.

use super::contract::{
    build_quality_gate, new_profile_id, CalibrationProfile, EngineInfo, GateResult, Measurements,
    ProfileEcho, ProfilePhrases, ProfileVad, APPROVED_ADDED_PHRASES, CORRIDOR_DB,
    ECHO_MARGIN_MAX_DB, ECHO_MARGIN_MIN_DB, END_EXTENSION_MAX_MS, FLOOR_MAX_DB, FLOOR_MIN_DB,
    MAX_END_MAX_MS, MAX_SPEECH_MAX_MS, MAX_SPEECH_MIN_MS, NOISE_MARGIN_MAX_DB, NOISE_MARGIN_MIN_DB,
    PAUSE_MAX_MS, PAUSE_MIN_MS, POST_SPEECH_GUARD_MAX_MS, POST_SPEECH_GUARD_MIN_MS, PRE_ROLL_MAX_MS,
    PRE_ROLL_MIN_MS, SCHEMA_V1, SOURCE_GUIDED_WIZARD, SPEECH_END_MAX_MS, SPEECH_END_MIN_MS,
    SPEECH_START_MAX_MS, SPEECH_START_MIN_MS,
    THRESHOLD_MAX_DB, THRESHOLD_MIN_DB,
};
use super::gates::{
    aggregate, classify_noise, evaluate_echo, evaluate_failure, evaluate_noise,
    evaluate_noise_accepted, evaluate_speech, evaluate_tempo, suppression_db, NoiseClass,
    StepEvaluation,
};
use super::meter::{round1, LiveReading, Meter, NoiseSummary, SpeechSummary, TempoSummary};
use crate::error::{VoiceError, VoiceResult};
use serde::{Deserialize, Serialize};

pub const NOISE_FLOOR_MS: u32 = 3_000;
/// Experimental: borderline noise measurements are extended automatically from
/// 3 s up to 6 s before the final classification.
pub const NOISE_FLOOR_MAX_MS: u32 = 6_000;
pub const SPEECH_LEVEL_MS: u32 = 5_000;
pub const TEMPO_MS: u32 = 10_000;
/// Qwen3-TTS 1.7B cold reload can take ~13-15 s before the first audio, so the
/// echo probe waits up to 30 s for playback start (still hard-limited).
pub const ECHO_PROBE_TIMEOUT_MS: u32 = 30_000;
pub const SESSION_TIMEOUT_MS: u64 = 300_000;
/// UI steps 1..7 (Consent, NoiseFloor, SpeechLevel, Tempo, PhraseReview, EchoCheck, Review).
pub const SESSION_STEPS: [&str; 7] = [
    "consent",
    "noise_floor",
    "speech_level",
    "tempo",
    "phrase_review",
    "echo_check",
    "review",
];

const NO_FRAMES_MESSAGE: &str =
    "Keine Mikrofonframes empfangen. Bitte Mikrofon und Eingabepegel prüfen und wiederholen.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Idle,
    NoiseFloor,
    SpeechLevel,
    Tempo,
    PhraseReview,
    EchoCheck,
    GateEvaluation,
    Review,
    Applying,
    Applied,
    Cancelled,
    Failed,
}

impl Phase {
    pub fn id(&self) -> &'static str {
        match self {
            Phase::Idle => "idle",
            Phase::NoiseFloor => "noise_floor",
            Phase::SpeechLevel => "speech_level",
            Phase::Tempo => "tempo",
            Phase::PhraseReview => "phrase_review",
            Phase::EchoCheck => "echo_check",
            Phase::GateEvaluation => "gate_evaluation",
            Phase::Review => "review",
            Phase::Applying => "applying",
            Phase::Applied => "applied",
            Phase::Cancelled => "cancelled",
            Phase::Failed => "failed",
        }
    }

    /// Active session phases (exclusive calibration mode holds the engine).
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            Phase::NoiseFloor
                | Phase::SpeechLevel
                | Phase::Tempo
                | Phase::PhraseReview
                | Phase::EchoCheck
                | Phase::GateEvaluation
                | Phase::Review
                | Phase::Applying
                | Phase::Failed
        )
    }

    /// 1-based UI step index (step 1 is the consent page before start).
    pub fn step_index(&self) -> u32 {
        match self {
            Phase::Idle | Phase::Cancelled => 0,
            Phase::NoiseFloor => 2,
            Phase::SpeechLevel => 3,
            Phase::Tempo => 4,
            Phase::PhraseReview => 5,
            Phase::EchoCheck => 6,
            Phase::GateEvaluation | Phase::Review | Phase::Applying | Phase::Applied | Phase::Failed => 7,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CalibError {
    pub code: String,
    pub message: String,
}

impl CalibError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self { code: code.to_string(), message: message.into() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EchoProbeResult {
    pub duration_ms: u32,
    pub suppression_db: f32,
    pub playback_level_dbfs: f32,
    pub mic_level_dbfs: f32,
}

/// What the engine has to do after a step action.
#[derive(Debug, Clone, PartialEq)]
pub enum StepCommand {
    /// Start a measurement window; frames arrive via `record_frame`.
    Measure { phase: Phase, duration_ms: u32 },
    /// Play the echo test phrase and report back via `finish_echo_probe`.
    StartEchoProbe,
    /// Run `evaluate_gates` now.
    EvaluateGates,
    /// Nothing further (retry reset to Review, etc.).
    None,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DeadlineEvent {
    None,
    /// Measurement window elapsed: finalize with the frames collected so far.
    MeasureDue,
    /// 5 minutes of inactivity: session cancelled.
    SessionTimeout,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProposalInput {
    pub engine_version: String,
    pub profile_id: String,
    pub created_ms: u64,
    pub now_ms: u64,
    pub microphone_hint: Option<String>,
    pub threshold_db: f32,
    pub noise_margin_db: f32,
    pub max_speech_ms: u32,
    pub pre_roll_ms: u32,
    pub echo_residual_margin_db: f32,
    pub post_speech_guard_ms: u32,
    pub use_standard: bool,
    /// Unchanged standard values used when a step is skipped or unsuitable.
    pub standard_noise_floor_dbfs: f32,
    pub standard_speech_start_ms: u32,
    pub standard_pause_ms: u32,
    pub standard_speech_end_ms: u32,
    pub standard_end_extension_ms: u32,
    pub standard_max_end_ms: u32,
}

pub struct WizardSession {
    pub phase: Phase,
    pub save_opt_in: bool,
    pub use_standard_phrases: bool,
    pub profile_id: String,
    pub created_ms: u64,
    pub last_activity_ms: u64,
    pub measuring: bool,
    pub measure_started_ms: Option<u64>,
    pub measure_deadline_ms: Option<u64>,
    pub device_fingerprint: String,
    pub noise: Option<NoiseSummary>,
    /// Experimental adaptive noise step state (all RAM only).
    pub noise_extended: bool,
    pub noise_class: Option<NoiseClass>,
    pub noise_warning: bool,
    /// Borderline summary kept while waiting for explicit user confirmation.
    pub noise_limited_summary: Option<NoiseSummary>,
    /// Last completed noise summary (including unsuitable results) for the
    /// aggregated signal-integrity diagnostics in the status.
    pub last_noise_summary: Option<NoiseSummary>,
    /// Unique id of the current/last measurement run (status, gates, logs).
    pub measure_run_id: Option<String>,
    /// CPAL/audio input errors counted during the current measurement run.
    pub audio_errors: u32,
    pub speech: Option<SpeechSummary>,
    pub tempo: Option<TempoSummary>,
    pub echo: Option<EchoProbeResult>,
    pub echo_measured: bool,
    pub echo_skipped: bool,
    pub noise_eval: Option<StepEvaluation>,
    pub speech_eval: Option<StepEvaluation>,
    pub tempo_eval: Option<StepEvaluation>,
    pub echo_eval: Option<StepEvaluation>,
    pub last_eval: Option<StepEvaluation>,
    pub step_passed: bool,
    pub gates: Vec<GateResult>,
    pub proposal: Option<CalibrationProfile>,
    pub error: Option<CalibError>,
    pub failed_step: Option<Phase>,
    pub step_duration_target_ms: u32,
    /// Steps skipped by the user; their standard values stay unchanged.
    pub skipped_steps: Vec<String>,
    /// Standard baseline noise floor for independently usable speech/tempo steps.
    pub standard_noise_floor_dbfs: f32,
    /// True when the session reached review through the standard path.
    pub standard_path: bool,
    meter: Option<Meter>,
    last_live: Option<LiveReading>,
}

fn clamp_f32(value: f32, min: f32, max: f32) -> f32 {
    if !value.is_finite() {
        min
    } else {
        value.clamp(min, max)
    }
}

/// Map measurements to a profile proposal inside all corridors, without
/// touching any protection field. Every value is clamped into its corridor;
/// the result still has to pass `CalibrationProfile::validate`.
pub fn propose_profile(
    input: &ProposalInput,
    noise: &NoiseSummary,
    speech: &SpeechSummary,
    tempo: &TempoSummary,
    echo: Option<&EchoProbeResult>,
    gates: &[GateResult],
) -> CalibrationProfile {
    propose_profile_for_steps(input, Some(noise), Some(speech), Some(tempo), echo, gates)
}

/// Build a profile from the steps that were actually measured. Missing or
/// skipped steps keep the unchanged standard values from `input`. All values
/// are still validated against the contract corridors and protection fields
/// are never part of the profile.
pub fn propose_profile_for_steps(
    input: &ProposalInput,
    noise: Option<&NoiseSummary>,
    speech: Option<&SpeechSummary>,
    tempo: Option<&TempoSummary>,
    echo: Option<&EchoProbeResult>,
    gates: &[GateResult],
) -> CalibrationProfile {
    let floor = clamp_f32(
        round1(noise.map(|n| n.noise_floor_dbfs).unwrap_or(input.standard_noise_floor_dbfs)),
        FLOOR_MIN_DB,
        FLOOR_MAX_DB,
    );
    let margin = clamp_f32(round1(input.noise_margin_db), NOISE_MARGIN_MIN_DB, NOISE_MARGIN_MAX_DB);
    let threshold = if noise.is_some() {
        clamp_f32(round1(floor + margin), THRESHOLD_MIN_DB, THRESHOLD_MAX_DB)
    } else {
        clamp_f32(round1(input.threshold_db), THRESHOLD_MIN_DB, THRESHOLD_MAX_DB)
    };
    let speech_start_ms = match speech {
        Some(s) => if s.snr_db < 20.0 { 120 } else { 90 },
        None => input.standard_speech_start_ms.clamp(SPEECH_START_MIN_MS, SPEECH_START_MAX_MS),
    };
    let pause_raw = match tempo {
        Some(t) => if t.pause_count >= 1 { t.pause_p50_ms as i64 } else { 400 },
        None => input.standard_pause_ms as i64,
    };
    let pause_ms = pause_raw.clamp(PAUSE_MIN_MS as i64, PAUSE_MAX_MS as i64) as u32;
    let (speech_end_ms, end_extension_ms, max_end_ms) = match tempo {
        Some(t) => {
            let end_raw = if t.pause_count >= 1 {
                (pause_raw + 300).max(t.pause_p90_ms as i64 + 300)
            } else {
                900
            };
            let speech_end = (end_raw.clamp(SPEECH_END_MIN_MS as i64, SPEECH_END_MAX_MS as i64) as u32)
                .max(pause_ms);
            let ext = t.pause_p90_ms.min(END_EXTENSION_MAX_MS);
            let max_end = (speech_end + ext + 500).clamp(speech_end, MAX_END_MAX_MS);
            (speech_end, ext, max_end)
        }
        None => {
            let speech_end = input
                .standard_speech_end_ms
                .clamp(SPEECH_END_MIN_MS, SPEECH_END_MAX_MS)
                .max(pause_ms);
            let ext = input.standard_end_extension_ms.min(END_EXTENSION_MAX_MS);
            let max_end = input.standard_max_end_ms.clamp(speech_end, MAX_END_MAX_MS);
            (speech_end, ext, max_end)
        }
    };
    let max_speech_ms = input.max_speech_ms.clamp(MAX_SPEECH_MIN_MS, MAX_SPEECH_MAX_MS);
    let pre_roll_ms = input.pre_roll_ms.clamp(PRE_ROLL_MIN_MS, PRE_ROLL_MAX_MS);
    let residual_margin_db = clamp_f32(
        round1(input.echo_residual_margin_db),
        ECHO_MARGIN_MIN_DB,
        ECHO_MARGIN_MAX_DB,
    );
    let post_speech_guard_ms = input
        .post_speech_guard_ms
        .clamp(POST_SPEECH_GUARD_MIN_MS, POST_SPEECH_GUARD_MAX_MS);
    let clipping = noise
        .map(|n| n.clipping_ratio)
        .unwrap_or(0.0)
        .max(speech.map(|s| s.clipping_ratio).unwrap_or(0.0))
        .max(tempo.map(|t| t.clipping_ratio).unwrap_or(0.0))
        .clamp(0.0, 1.0);
    let measurements = Measurements {
        noise_floor_dbfs: floor,
        speech_level_dbfs: clamp_f32(round1(speech.map(|s| s.speech_level_dbfs).unwrap_or(0.0)), -100.0, 0.0),
        snr_db: clamp_f32(round1(speech.map(|s| s.snr_db).unwrap_or(0.0)), 0.0, 100.0),
        clipping_ratio: clipping,
        speech_ratio: speech.map(|s| s.speech_ratio).unwrap_or(0.0).clamp(0.0, 1.0),
        syllables_per_second: clamp_f32(tempo.map(|t| t.syllables_per_second).unwrap_or(0.0), 0.0, 20.0),
        pause_p50_ms: tempo.map(|t| t.pause_p50_ms.min(10_000)).unwrap_or(0),
        pause_p90_ms: tempo.map(|t| t.pause_p90_ms.min(10_000)).unwrap_or(0),
    };
    let mut gates_effective = gates.to_vec();
    if gates_effective.is_empty() {
        gates_effective.push(GateResult::min("standard_values", 1.0, 1.0));
    }
    let created = input.created_ms.min(input.now_ms.max(input.created_ms));
    let updated = input.now_ms.max(created);
    CalibrationProfile {
        schema: SCHEMA_V1.to_string(),
        profile_id: input.profile_id.clone(),
        created_utc_ms: created,
        updated_utc_ms: updated,
        engine: EngineInfo { name: "ferrum-voice".to_string(), version: input.engine_version.clone() },
        source: SOURCE_GUIDED_WIZARD.to_string(),
        microphone_hint: input.microphone_hint.clone(),
        measurements,
        quality_gate: build_quality_gate(&gates_effective),
        vad: ProfileVad {
            threshold_db: threshold,
            baseline_threshold_dbfs: threshold,
            threshold_corridor_db: CORRIDOR_DB,
            noise_margin_db: margin,
            noise_floor_baseline_dbfs: floor,
            noise_floor_corridor_db: CORRIDOR_DB,
            speech_start_ms,
            pause_ms,
            speech_end_ms,
            max_speech_ms,
            end_extension_ms,
            max_end_ms,
        },
        pre_roll_ms,
        echo: ProfileEcho {
            measured: echo.is_some(),
            residual_margin_db,
            post_speech_guard_ms,
        },
        phrases: ProfilePhrases {
            standard_version: 1,
            use_standard: input.use_standard,
            added: if input.use_standard {
                APPROVED_ADDED_PHRASES.iter().map(|s| s.to_string()).collect()
            } else {
                Vec::new()
            },
        },
    }
}

impl WizardSession {
    pub fn new(
        now_ms: u64,
        save_opt_in: bool,
        use_standard_phrases: bool,
        device_fingerprint: impl Into<String>,
        profile_id: Option<String>,
        created_ms: Option<u64>,
    ) -> Self {
        let created = created_ms.unwrap_or(now_ms);
        Self {
            phase: Phase::NoiseFloor,
            save_opt_in,
            use_standard_phrases,
            profile_id: profile_id.unwrap_or_else(|| new_profile_id(now_ms, 0)),
            created_ms: created,
            last_activity_ms: now_ms,
            measuring: false,
            measure_started_ms: None,
            measure_deadline_ms: None,
            device_fingerprint: device_fingerprint.into(),
            noise: None,
            noise_extended: false,
            noise_class: None,
            noise_warning: false,
            noise_limited_summary: None,
            last_noise_summary: None,
            measure_run_id: None,
            audio_errors: 0,
            speech: None,
            tempo: None,
            echo: None,
            echo_measured: false,
            echo_skipped: false,
            noise_eval: None,
            speech_eval: None,
            tempo_eval: None,
            echo_eval: None,
            last_eval: None,
            step_passed: false,
            gates: Vec::new(),
            proposal: None,
            error: None,
            failed_step: None,
            step_duration_target_ms: 0,
            skipped_steps: Vec::new(),
            standard_noise_floor_dbfs: -60.0,
            standard_path: false,
            meter: None,
            last_live: None,
        }
    }

    fn touch(&mut self, now_ms: u64) {
        self.last_activity_ms = self.last_activity_ms.max(now_ms);
    }

    pub fn live(&self) -> Option<LiveReading> {
        self.last_live.clone()
    }

    pub fn meter_duration_ms(&self) -> u32 {
        self.meter.as_ref().map(|m| m.duration_ms()).unwrap_or(0)
    }

    pub fn clear_meter(&mut self) {
        self.meter = None;
        self.measuring = false;
        self.measure_started_ms = None;
        self.measure_deadline_ms = None;
    }

    fn fail(&mut self, code: &str, message: &str, step: Phase) {
        self.phase = Phase::Failed;
        self.error = Some(CalibError::new(code, message));
        self.failed_step = Some(step);
        self.clear_meter();
        self.meter = None;
    }

    /// `begin` (also confirms PhraseReview) or restarts the current step.
    pub fn begin(&mut self, now_ms: u64, aec_active: bool, frame_ms: u32) -> VoiceResult<StepCommand> {
        self.touch(now_ms);
        match self.phase {
            Phase::NoiseFloor | Phase::SpeechLevel | Phase::Tempo => {
                if self.measuring {
                    return Err(VoiceError::new("calib_step_running", "Messung laeuft bereits"));
                }
                let duration_ms = match self.phase {
                    Phase::NoiseFloor => NOISE_FLOOR_MS,
                    Phase::SpeechLevel => SPEECH_LEVEL_MS,
                    Phase::Tempo => TEMPO_MS,
                    _ => 0,
                };
                let mut meter = Meter::new(frame_ms.max(10), -45.0);
                self.skipped_steps.retain(|s| s != self.phase.id());
                if !matches!(self.phase, Phase::NoiseFloor) {
                    let floor = self
                        .noise
                        .as_ref()
                        .map(|n| n.noise_floor_dbfs)
                        .unwrap_or(self.standard_noise_floor_dbfs);
                    meter.set_noise_reference(floor);
                } else {
                    self.noise_extended = false;
                    self.noise_class = None;
                    self.noise_warning = false;
                    self.noise_limited_summary = None;
                    self.last_noise_summary = None;
                }
                self.audio_errors = 0;
                self.measure_run_id = Some(format!("measure-{}-{now_ms}", self.phase.id()));
                self.meter = Some(meter);
                self.measuring = true;
                self.measure_started_ms = Some(now_ms);
                self.measure_deadline_ms = Some(now_ms + duration_ms as u64);
                self.step_duration_target_ms = duration_ms;
                self.last_eval = None;
                self.step_passed = false;
                self.error = None;
                Ok(StepCommand::Measure { phase: self.phase, duration_ms })
            }
            Phase::PhraseReview => {
                self.error = None;
                if aec_active {
                    self.echo_skipped = false;
                    self.phase = Phase::EchoCheck;
                    Ok(StepCommand::None)
                } else {
                    self.echo_skipped = true;
                    self.echo_measured = false;
                    self.echo = None;
                    self.echo_eval = None;
                    self.phase = Phase::GateEvaluation;
                    Ok(StepCommand::EvaluateGates)
                }
            }
            Phase::EchoCheck => {
                if self.measuring {
                    return Err(VoiceError::new("calib_step_running", "Echopruefung laeuft bereits"));
                }
                if !aec_active {
                    return Err(VoiceError::new(
                        "calib_aec_inactive",
                        "Echo-Messung nur mit aktivem AEC moeglich",
                    ));
                }
                self.measuring = true;
                self.measure_started_ms = Some(now_ms);
                self.measure_deadline_ms = Some(now_ms + ECHO_PROBE_TIMEOUT_MS as u64);
                self.step_duration_target_ms = ECHO_PROBE_TIMEOUT_MS;
                self.last_eval = None;
                self.step_passed = false;
                self.error = None;
                self.echo_skipped = false;
                Ok(StepCommand::StartEchoProbe)
            }
            Phase::GateEvaluation => Ok(StepCommand::EvaluateGates),
            Phase::Failed => {
                self.retry(now_ms)?;
                match self.phase {
                    Phase::Review => Ok(StepCommand::None),
                    Phase::EchoCheck => Ok(StepCommand::None),
                    _ => self.begin(now_ms, aec_active, frame_ms),
                }
            }
            _ => Err(VoiceError::new("calib_invalid_phase", "Aktion in diesem Zustand nicht erlaubt")),
        }
    }

    /// Reset only the affected step; earlier measurements stay valid.
    pub fn retry(&mut self, now_ms: u64) -> VoiceResult<Phase> {
        self.touch(now_ms);
        let target = if self.phase == Phase::Failed {
            self.failed_step
        } else if matches!(
            self.phase,
            Phase::NoiseFloor | Phase::SpeechLevel | Phase::Tempo | Phase::EchoCheck
        ) {
            Some(self.phase)
        } else {
            None
        };
        let Some(mut target) = target else {
            return Err(VoiceError::new("calib_invalid_phase", "Kein wiederholbarer Schritt aktiv"));
        };
        match target {
            Phase::NoiseFloor => {
                self.noise = None;
                self.noise_eval = None;
                self.noise_extended = false;
                self.noise_class = None;
                self.noise_warning = false;
                self.noise_limited_summary = None;
                self.last_noise_summary = None;
                self.measure_run_id = None;
                self.audio_errors = 0;
            }
            Phase::SpeechLevel => {
                self.speech = None;
                self.speech_eval = None;
            }
            Phase::Tempo => {
                self.tempo = None;
                self.tempo_eval = None;
            }
            Phase::EchoCheck => {
                self.echo = None;
                self.echo_eval = None;
                self.echo_measured = false;
                self.echo_skipped = false;
            }
            Phase::PhraseReview => {}
            Phase::Review => {
                // Retry after a gate/validation failure re-evaluates the kept
                // measurements; never land in Review without a proposal.
                self.proposal = None;
                self.gates = Vec::new();
                target = Phase::GateEvaluation;
            }
            _ => return Err(VoiceError::new("calib_invalid_phase", "Kein wiederholbarer Schritt aktiv")),
        }
        self.phase = target;
        self.error = None;
        self.failed_step = None;
        self.step_passed = false;
        self.last_eval = None;
        self.clear_meter();
        Ok(target)
    }

    fn mark_skipped(&mut self, step: &str) {
        if !self.skipped_steps.iter().any(|s| s == step) {
            self.skipped_steps.push(step.to_string());
        }
    }

    /// Skip the current step without any measurement. Its standard values stay
    /// unchanged; all other measurements remain valid.
    pub fn skip_current(&mut self, now_ms: u64) -> VoiceResult<Phase> {
        if !self.phase.is_active() || matches!(self.phase, Phase::Applying | Phase::Failed) {
            if self.phase == Phase::Failed {
                let failed = self.failed_step.unwrap_or(Phase::NoiseFloor);
                return self.skip_step_phase(failed, now_ms);
            }
            return Err(VoiceError::new("calib_invalid_phase", "Kein ueberspringbarer Schritt aktiv"));
        }
        let phase = self.phase;
        self.skip_step_phase(phase, now_ms)
    }

    fn skip_step_phase(&mut self, phase: Phase, now_ms: u64) -> VoiceResult<Phase> {
        self.touch(now_ms);
        self.clear_meter();
        self.error = None;
        self.failed_step = None;
        self.last_eval = None;
        self.step_passed = false;
        match phase {
            Phase::NoiseFloor => {
                self.mark_skipped("noise_floor");
                self.noise = None;
                self.noise_eval = None;
                self.noise_limited_summary = None;
                self.noise_warning = false;
                self.phase = Phase::SpeechLevel;
            }
            Phase::SpeechLevel => {
                self.mark_skipped("speech_level");
                self.speech = None;
                self.speech_eval = None;
                self.phase = Phase::Tempo;
            }
            Phase::Tempo => {
                self.mark_skipped("tempo");
                self.tempo = None;
                self.tempo_eval = None;
                self.phase = Phase::PhraseReview;
            }
            Phase::PhraseReview => {
                self.mark_skipped("phrase_review");
                self.phase = Phase::EchoCheck;
            }
            Phase::EchoCheck => {
                self.mark_skipped("echo_check");
                self.echo_skipped = true;
                self.echo_measured = false;
                self.echo = None;
                self.echo_eval = None;
                self.phase = Phase::GateEvaluation;
            }
            Phase::GateEvaluation | Phase::Review => {
                self.skip_remaining(now_ms);
            }
            _ => return Err(VoiceError::new("calib_invalid_phase", "Kein ueberspringbarer Schritt aktiv")),
        }
        Ok(self.phase)
    }

    fn skip_remaining(&mut self, now_ms: u64) {
        self.touch(now_ms);
        self.clear_meter();
        if self.noise.is_none() {
            self.mark_skipped("noise_floor");
            self.noise_eval = None;
            self.noise_limited_summary = None;
            self.noise_warning = false;
        }
        if self.speech.is_none() {
            self.mark_skipped("speech_level");
            self.speech_eval = None;
        }
        if self.tempo.is_none() {
            self.mark_skipped("tempo");
            self.tempo_eval = None;
        }
        if !self.echo_measured {
            self.mark_skipped("echo_check");
            self.echo_eval = None;
        }
        if self.noise_eval.is_none() {
            self.noise_eval = self.noise.as_ref().map(evaluate_noise);
        }
        self.echo_skipped = !self.echo_measured;
        self.error = None;
        self.failed_step = None;
        self.phase = Phase::GateEvaluation;
    }

    /// Optional path: continue with unchanged standard values. Measured steps
    /// stay available for review; all missing steps are marked as skipped.
    pub fn continue_with_standard(&mut self, now_ms: u64) -> VoiceResult<()> {
        if !self.phase.is_active() && self.phase != Phase::Failed {
            return Err(VoiceError::new("calib_invalid_phase", "Keine aktive Kalibrierungssitzung"));
        }
        if matches!(self.phase, Phase::Applying) {
            return Err(VoiceError::new("calib_invalid_phase", "Uebernahme laeuft bereits"));
        }
        if self.phase == Phase::Failed {
            let failed = self.failed_step.unwrap_or(Phase::NoiseFloor);
            match failed {
                Phase::NoiseFloor => { self.noise = None; self.mark_skipped("noise_floor"); }
                Phase::SpeechLevel => { self.speech = None; self.mark_skipped("speech_level"); }
                Phase::Tempo => { self.tempo = None; self.mark_skipped("tempo"); }
                Phase::EchoCheck => { self.echo = None; self.echo_measured = false; self.mark_skipped("echo_check"); }
                Phase::PhraseReview => { self.mark_skipped("phrase_review"); }
                Phase::Review | Phase::GateEvaluation => {
                    // A failed overall gate: the standard path keeps all standard
                    // values and does not reuse the failed measurement.
                    self.noise = None; self.speech = None; self.tempo = None;
                    self.echo = None; self.echo_measured = false;
                    self.noise_eval = None; self.speech_eval = None; self.tempo_eval = None; self.echo_eval = None;
                }
                _ => {}
            }
        }
        self.skip_remaining(now_ms);
        self.standard_path = true;
        Ok(())
    }

    /// Reopen any step from an active session (for example from Review).
    /// Other measurements are kept; the reopened step is cleared for a new run.
    pub fn reopen_step(&mut self, target: Phase, now_ms: u64) -> VoiceResult<Phase> {
        if !self.phase.is_active() || matches!(self.phase, Phase::Applying) {
            return Err(VoiceError::new("calib_invalid_phase", "Kein wiederholbarer Schritt aktiv"));
        }
        if !matches!(
            target,
            Phase::NoiseFloor | Phase::SpeechLevel | Phase::Tempo | Phase::PhraseReview | Phase::EchoCheck
        ) {
            return Err(VoiceError::new("calib_invalid_phase", "Unbekannter Kalibrierungsschritt"));
        }
        self.touch(now_ms);
        self.clear_meter();
        self.skipped_steps.retain(|s| s != target.id());
        self.error = None;
        self.failed_step = None;
        self.step_passed = false;
        self.last_eval = None;
        self.noise_limited_summary = None;
        self.proposal = None;
        self.gates = Vec::new();
        match target {
            Phase::NoiseFloor => {
                self.noise = None;
                self.noise_eval = None;
                self.noise_class = None;
                self.noise_warning = false;
            }
            Phase::SpeechLevel => {
                self.speech = None;
                self.speech_eval = None;
            }
            Phase::Tempo => {
                self.tempo = None;
                self.tempo_eval = None;
            }
            Phase::EchoCheck => {
                self.echo = None;
                self.echo_eval = None;
                self.echo_measured = false;
                self.echo_skipped = false;
            }
            Phase::PhraseReview => {}
            _ => {}
        }
        self.phase = target;
        self.standard_path = false;
        Ok(target)
    }

    pub fn skip_echo(&mut self, now_ms: u64) -> VoiceResult<()> {
        self.skip_current(now_ms)?;
        Ok(())
    }

    /// Record a synchronised pair of AEC-cleaned and raw microphone frames.
    /// Only aggregate levels are kept; no audio samples are stored.
    pub fn record_frame_with_raw(
        &mut self,
        frame: &[f32],
        raw_frame: &[f32],
        _now_ms: u64,
        threshold_hint_db: f32,
    ) -> bool {
        if !self.measuring {
            return false;
        }
        let Some(meter) = self.meter.as_mut() else {
            return false;
        };
        if matches!(self.phase, Phase::NoiseFloor) {
            meter.set_threshold_hint(threshold_hint_db);
        }
        meter.push_with_raw(frame, raw_frame);
        self.last_live = Some(meter.live());
        if matches!(self.phase, Phase::NoiseFloor | Phase::SpeechLevel | Phase::Tempo) {
            meter.duration_ms() >= self.step_duration_target_ms
        } else {
            false
        }
    }

    /// CPAL/audio errors counted by the engine since this measurement started.
    pub fn set_audio_errors(&mut self, errors: u32) {
        self.audio_errors = errors;
    }

    /// Record one microphone frame into the active measurement step.
    /// Returns true when the target window length is reached.
    pub fn record_frame(&mut self, frame: &[f32], _now_ms: u64, threshold_hint_db: f32) -> bool {
        if !self.measuring {
            return false;
        }
        let Some(meter) = self.meter.as_mut() else {
            return false;
        };
        if matches!(self.phase, Phase::NoiseFloor) {
            meter.set_threshold_hint(threshold_hint_db);
        }
        meter.push(frame);
        self.last_live = Some(meter.live());
        if matches!(self.phase, Phase::NoiseFloor | Phase::SpeechLevel | Phase::Tempo) {
            meter.duration_ms() >= self.step_duration_target_ms
        } else {
            false
        }
    }

    /// Experimental adaptive noise step: borderline measurements are extended
    /// automatically from 3 s up to 6 s while the meter keeps collecting frames.
    fn maybe_extend_noise(&mut self, now_ms: u64) -> bool {
        if self.phase != Phase::NoiseFloor || !self.measuring {
            return false;
        }
        let Some(meter) = self.meter.as_ref() else {
            return false;
        };
        if meter.frames() == 0 {
            return false;
        }
        let mut summary = meter.noise_summary_for_target(self.step_duration_target_ms);
        summary.audio_errors = self.audio_errors;
        let class = classify_noise(&summary);
        self.noise_class = Some(class);
        self.last_live = Some(meter.live());
        if class != NoiseClass::Limited || self.noise_extended || meter.duration_ms() >= NOISE_FLOOR_MAX_MS {
            return false;
        }
        self.noise_extended = true;
        self.step_duration_target_ms = NOISE_FLOOR_MAX_MS;
        let started = self.measure_started_ms.unwrap_or(now_ms);
        self.measure_deadline_ms = Some(started + NOISE_FLOOR_MAX_MS as u64);
        let _ = self.touch(now_ms);
        true
    }

    /// Explicit continue after a limited (borderline) noise measurement. The
    /// other quality criteria must pass; the stability gate then records the
    /// experimental warning ceiling and stays visibly marked as a warning.
    pub fn accept_noise_warning(&mut self, now_ms: u64) -> VoiceResult<()> {
        if self.phase != Phase::NoiseFloor || self.measuring {
            return Err(VoiceError::new("calib_invalid_phase", "Aktion in diesem Zustand nicht erlaubt"));
        }
        let Some(summary) = self.noise_limited_summary.clone() else {
            return Err(VoiceError::new(
                "calib_no_noise_warning",
                "Keine grenzwertige Grundrauschmessung zum Fortfahren vorhanden",
            ));
        };
        let eval = evaluate_noise_accepted(&summary);
        if !eval.passed {
            return Err(VoiceError::new(
                "calib_noise_not_acceptable",
                "Die Messbedingungen sind für eine Fortsetzung mit Hinweis nicht geeignet. Bitte erneut messen.",
            ));
        }
        self.touch(now_ms);
        self.noise_limited_summary = None;
        self.noise = Some(summary);
        self.noise_warning = true;
        self.noise_eval = Some(eval.clone());
        self.last_eval = Some(eval);
        self.step_passed = true;
        self.error = None;
        self.phase = Phase::SpeechLevel;
        Ok(())
    }

    /// Evaluate the frames collected for the current step and advance on pass.
    pub fn finalize_measure(&mut self, now_ms: u64) -> VoiceResult<Phase> {
        self.touch(now_ms);
        let phase = self.phase;
        if phase == Phase::NoiseFloor && self.maybe_extend_noise(now_ms) {
            return Ok(Phase::NoiseFloor);
        }
        let meter = match self.meter.take() {
            Some(m) => m,
            None => {
                return Err(VoiceError::new("calib_no_measurement", "Keine laufende Messung vorhanden"))
            }
        };
        self.last_live = Some(meter.live());
        self.measuring = false;
        self.measure_started_ms = None;
        self.measure_deadline_ms = None;
        let frames = meter.frames();
        match phase {
            Phase::NoiseFloor => {
                let summary = if frames == 0 {
                    None
                } else {
                    let mut s = meter.noise_summary_for_target(self.step_duration_target_ms);
                    s.run_id = self.measure_run_id.clone().unwrap_or_default();
                    s.audio_errors = self.audio_errors;
                    Some(s)
                };
                let class = summary.as_ref().map(classify_noise).unwrap_or(NoiseClass::Unsuitable);
                if frames > 0 {
                    self.noise_class = Some(class);
                    self.last_noise_summary = summary.clone();
                }
                let eval = if frames == 0 {
                    evaluate_failure("frames_min", NO_FRAMES_MESSAGE)
                } else {
                    evaluate_noise(summary.as_ref().unwrap())
                };
                self.noise_eval = Some(eval.clone());
                self.last_eval = Some(eval.clone());
                self.step_passed = eval.passed;
                match (class, summary) {
                    (NoiseClass::Stable, Some(sum)) if eval.passed => {
                        self.noise = Some(sum);
                        self.noise_limited_summary = None;
                        self.phase = Phase::SpeechLevel;
                        self.error = None;
                    }
                    (NoiseClass::Limited, Some(sum)) => {
                        // Warning instead of hard block: user may continue with hint.
                        self.noise = None;
                        self.noise_limited_summary = Some(sum);
                    }
                    _ => {
                        self.noise = None;
                        self.noise_limited_summary = None;
                    }
                }
            }
            Phase::SpeechLevel => {
                let noise_floor = self
                    .noise
                    .as_ref()
                    .map(|n| n.noise_floor_dbfs)
                    .unwrap_or(self.standard_noise_floor_dbfs);
                let speech = meter.speech_summary(noise_floor);
                let eval = if frames == 0 {
                    evaluate_failure("frames_min", NO_FRAMES_MESSAGE)
                } else {
                    evaluate_speech(&speech)
                };
                self.speech_eval = Some(eval.clone());
                self.last_eval = Some(eval.clone());
                self.step_passed = eval.passed;
                if eval.passed {
                    self.speech = Some(speech);
                    self.phase = Phase::Tempo;
                    self.error = None;
                }
            }
            Phase::Tempo => {
                let noise_floor = self
                    .noise
                    .as_ref()
                    .map(|n| n.noise_floor_dbfs)
                    .unwrap_or(self.standard_noise_floor_dbfs);
                let tempo = meter.tempo_summary(noise_floor);
                let eval = if frames == 0 {
                    evaluate_failure("frames_min", NO_FRAMES_MESSAGE)
                } else {
                    evaluate_tempo(&tempo)
                };
                self.tempo_eval = Some(eval.clone());
                self.last_eval = Some(eval.clone());
                self.step_passed = eval.passed;
                if eval.passed {
                    self.tempo = Some(tempo);
                    self.phase = Phase::PhraseReview;
                    self.error = None;
                }
            }
            _ => {
                return Err(VoiceError::new("calib_invalid_phase", "Kein Messschritt aktiv"));
            }
        }
        Ok(self.phase)
    }

    /// Report the echo probe measurement (playback level vs. microphone residual).
    pub fn finish_echo_probe(
        &mut self,
        now_ms: u64,
        duration_ms: u32,
        playback_level_dbfs: f32,
        mic_level_dbfs: f32,
        aec_active: bool,
    ) -> VoiceResult<bool> {
        if self.phase != Phase::EchoCheck {
            return Err(VoiceError::new("calib_invalid_phase", "Echo-Schritt ist nicht aktiv"));
        }
        self.touch(now_ms);
        self.clear_meter();
        let suppression = suppression_db(playback_level_dbfs, mic_level_dbfs);
        let eval = evaluate_echo(duration_ms, suppression);
        self.echo_eval = Some(eval.clone());
        self.last_eval = Some(eval.clone());
        self.step_passed = eval.passed && aec_active;
        if eval.passed && aec_active {
            self.echo = Some(EchoProbeResult {
                duration_ms,
                suppression_db: suppression,
                playback_level_dbfs: round1(playback_level_dbfs),
                mic_level_dbfs: round1(mic_level_dbfs),
            });
            self.echo_measured = true;
            self.echo_skipped = false;
            self.phase = Phase::GateEvaluation;
            self.error = None;
        } else {
            self.echo = None;
            self.echo_measured = false;
            self.error = None;
        }
        Ok(self.step_passed)
    }

    pub fn echo_timeout(&mut self, now_ms: u64) -> VoiceResult<()> {
        if self.phase != Phase::EchoCheck || !self.measuring {
            return Ok(());
        }
        self.touch(now_ms);
        self.clear_meter();
        let eval = evaluate_failure(
            "echo_timeout",
            "Echopruefung hat das Zeitlimit ueberschritten. Bitte Ausgabegeraet pruefen und wiederholen.",
        );
        self.echo_eval = Some(eval.clone());
        self.last_eval = Some(eval);
        self.step_passed = false;
        self.echo = None;
        self.echo_measured = false;
        Ok(())
    }

    /// Aggregate all step gates, build the proposal and enter Review.
    pub fn evaluate_gates(&mut self, input: &ProposalInput) -> VoiceResult<()> {
        if self.phase != Phase::GateEvaluation {
            return Err(VoiceError::new("calib_invalid_phase", "Gate-Auswertung ist nicht aktiv"));
        }
        let base_evals: Vec<StepEvaluation> = [
            self.noise_eval.clone(),
            self.speech_eval.clone(),
            self.tempo_eval.clone(),
        ]
        .into_iter()
        .flatten()
        .collect();
        let mut evals = base_evals.clone();
        if self.echo_measured {
            if let Some(e) = &self.echo_eval {
                evals.push(e.clone());
            }
        }
        let gates = aggregate(&evals);
        let echo_ok = if self.echo_measured {
            self.echo_eval.as_ref().map(|e| e.passed).unwrap_or(false)
        } else {
            self.echo_skipped || self.echo_eval.is_none()
        };
        let all_passed = base_evals.iter().all(|e| e.passed) && echo_ok;
        if !all_passed {
            self.fail(
                "calib_gate_not_passed",
                "Qualitaetsgate nicht bestanden – keine Uebernahme",
                Phase::Review,
            );
            return Ok(());
        }
        let echo = if self.echo_measured { self.echo.clone() } else { None };
        let noise = self.noise.clone();
        let speech = self.speech.clone();
        let tempo = self.tempo.clone();
        if noise.is_none() {
            self.mark_skipped("noise_floor");
        }
        if speech.is_none() {
            self.mark_skipped("speech_level");
        }
        if tempo.is_none() {
            self.mark_skipped("tempo");
        }
        if !self.echo_measured {
            self.mark_skipped("echo_check");
        }
        let profile = propose_profile_for_steps(
            input,
            noise.as_ref(),
            speech.as_ref(),
            tempo.as_ref(),
            echo.as_ref(),
            &gates,
        );
        if let Err(err) = profile.validate() {
            self.fail(&err.code, &err.message, Phase::Review);
            return Ok(());
        }
        self.gates = profile.quality_gate.gates.clone();
        self.proposal = Some(profile);
        self.phase = Phase::Review;
        self.error = None;
        self.failed_step = None;
        self.step_passed = true;
        self.last_activity_ms = self.last_activity_ms.max(input.now_ms);
        Ok(())
    }

    /// Register an engine-side error (echo probe start failed, device change...).
    pub fn fail_phase(&mut self, code: &str, message: &str, step: Phase) {
        self.fail(code, message, step);
    }

    pub fn mark_applying(&mut self) -> VoiceResult<()> {
        if self.phase != Phase::Review {
            return Err(VoiceError::new("calib_invalid_phase", "Uebernahme nur in der Pruefung moeglich"));
        }
        self.phase = Phase::Applying;
        Ok(())
    }

    pub fn mark_applied(&mut self, now_ms: u64) {
        self.touch(now_ms);
        self.clear_meter();
        self.phase = Phase::Applied;
        self.error = None;
        self.failed_step = None;
    }

    pub fn check_device(&mut self, fingerprint: &str) -> bool {
        if self.phase.is_active() && self.device_fingerprint != fingerprint {
            self.fail(
                "device_changed",
                "Mikrofon hat sich waehrend der Kalibrierung geaendert. Bitte neu starten.",
                Phase::NoiseFloor,
            );
            return false;
        }
        true
    }

    /// Abort: drop all wizard measurements and proposal. Active engine
    /// settings stay untouched.
    pub fn abort(&mut self, now_ms: u64) {
        if !self.phase.is_active() {
            return;
        }
        self.touch(now_ms);
        self.phase = Phase::Cancelled;
        self.error = None;
        self.failed_step = None;
        self.clear_meter();
        self.noise = None;
        self.noise_extended = false;
        self.noise_class = None;
        self.noise_warning = false;
        self.noise_limited_summary = None;
        self.last_noise_summary = None;
        self.measure_run_id = None;
        self.audio_errors = 0;
        self.speech = None;
        self.tempo = None;
        self.echo = None;
        self.echo_measured = false;
        self.noise_eval = None;
        self.speech_eval = None;
        self.tempo_eval = None;
        self.echo_eval = None;
        self.last_eval = None;
        self.skipped_steps.clear();
        self.standard_path = false;
        self.gates = Vec::new();
        self.proposal = None;
        self.last_live = None;
    }

    pub fn close(&mut self) {
        if matches!(self.phase, Phase::Applied | Phase::Cancelled | Phase::Failed) {
            self.phase = Phase::Idle;
        }
    }

    /// Called periodically by the engine timer task.
    pub fn check_deadlines(&mut self, now_ms: u64) -> DeadlineEvent {
        if self.phase == Phase::Cancelled || self.phase == Phase::Idle || self.phase == Phase::Applied {
            return DeadlineEvent::None;
        }
        if self.measuring {
            if let Some(deadline) = self.measure_deadline_ms {
                if now_ms >= deadline {
                    return DeadlineEvent::MeasureDue;
                }
            }
        }
        if self.phase.is_active() && now_ms >= self.last_activity_ms.saturating_add(SESSION_TIMEOUT_MS) {
            self.abort(now_ms);
            self.error = Some(CalibError::new(
                "calib_timeout",
                "Kalibrierung nach 5 Minuten Inaktivitaet abgebrochen. Einstellungen unveraendert.",
            ));
            return DeadlineEvent::SessionTimeout;
        }
        DeadlineEvent::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calibration::meter::testgen::{noise_frame, syllables};

    fn input(session: &WizardSession, now_ms: u64) -> ProposalInput {
        ProposalInput {
            engine_version: "0.1.0".to_string(),
            profile_id: session.profile_id.clone(),
            created_ms: session.created_ms,
            now_ms,
            microphone_hint: Some("Test Mikrofon".to_string()),
            threshold_db: -42.0,
            noise_margin_db: 9.0,
            max_speech_ms: 15_000,
            pre_roll_ms: 240,
            echo_residual_margin_db: 6.0,
            post_speech_guard_ms: 400,
            use_standard: session.use_standard_phrases,
            standard_noise_floor_dbfs: -51.0,
            standard_speech_start_ms: 90,
            standard_pause_ms: 400,
            standard_speech_end_ms: 900,
            standard_end_extension_ms: 650,
            standard_max_end_ms: 2200,
        }
    }

    fn quiet_frames(count: usize) -> Vec<f32> {
        let mut seed = 5u64;
        let mut out = Vec::new();
        for _ in 0..count {
            out.extend(noise_frame(&mut seed, 0.001, 480));
        }
        out
    }

    fn speech_frames() -> Vec<f32> {
        let mut seed = 9u64;
        let mut out = Vec::new();
        let mut phase = 0.0f32;
        for i in 0..167 {
            if (35..135).contains(&i) {
                for _ in 0..480 {
                    phase += 2.0 * std::f32::consts::PI * 220.0 / 16_000.0;
                    out.push(phase.sin() * 0.12);
                }
            } else {
                out.extend(noise_frame(&mut seed, 0.001, 480));
            }
        }
        out
    }

    fn tempo_frames() -> Vec<f32> {
        let mut out = Vec::new();
        out.extend(std::iter::repeat(0.0).take(16_000 * 300 / 1000));
        for s in 0..3 {
            out.extend(syllables(220.0 + s as f32 * 25.0, 0.12, 6, if s < 2 { 600 } else { 0 }));
        }
        out.extend(std::iter::repeat(0.0).take(16_000 * 200 / 1000));
        // pad to the next whole 30 ms frame and >= 10 s (10.05 s)
        let target = 16_000 * 10 + 800;
        if out.len() < target {
            out.extend(std::iter::repeat(0.0).take(target - out.len()));
        }
        out
    }

    fn feed_step(session: &mut WizardSession, samples: &[f32], now_ms: u64) {
        let reached = {
            let frame_len = 480;
            let mut done = false;
            for chunk in samples.chunks_exact(frame_len) {
                if session.record_frame(chunk, now_ms, -45.0) {
                    done = true;
                    break;
                }
            }
            done
        };
        if reached {
            session.finalize_measure(now_ms).unwrap();
        }
    }

    fn run_to_review(session: &mut WizardSession, aec: bool, now_ms: u64) {
        session.begin(now_ms, aec, 30).unwrap();
        feed_step(session, &quiet_frames(100), now_ms);
        assert_eq!(session.phase, Phase::SpeechLevel, "noise step failed: {:?}", session.last_eval);
        session.begin(now_ms, aec, 30).unwrap();
        feed_step(session, &speech_frames(), now_ms);
        assert_eq!(session.phase, Phase::Tempo, "speech step failed: {:?}", session.last_eval);
        session.begin(now_ms, aec, 30).unwrap();
        feed_step(session, &tempo_frames(), now_ms);
        assert_eq!(session.phase, Phase::PhraseReview, "tempo step failed: {:?}", session.last_eval);
        session.begin(now_ms, aec, 30).unwrap();
        if aec {
            assert_eq!(session.phase, Phase::EchoCheck);
            assert_eq!(session.begin(now_ms, aec, 30).unwrap(), StepCommand::StartEchoProbe);
            assert!(session.finish_echo_probe(now_ms + 100, 1500, -18.0, -80.0, true).unwrap());
            assert_eq!(session.phase, Phase::GateEvaluation);
        } else {
            assert_eq!(session.phase, Phase::GateEvaluation);
        }
        session.evaluate_gates(&input(session, now_ms + 200)).unwrap();
    }

    #[test]
    fn t_cal_05_full_wizard_happy_path_with_echo() {
        let mut s = WizardSession::new(1_000, true, true, "mic-a", None, None);
        assert_eq!(s.phase, Phase::NoiseFloor);
        assert_eq!(s.phase.step_index(), 2);
        run_to_review(&mut s, true, 1_000);
        assert_eq!(s.phase, Phase::Review, "err={:?} eval={:?}", s.error, s.last_eval);
        let proposal = s.proposal.clone().unwrap();
        proposal.validate().unwrap();
        assert!(proposal.echo.measured);
        assert!(proposal.phrases.added.contains(&"wait".to_string()));
        assert!(proposal.echo.residual_margin_db >= 0.0 && proposal.echo.residual_margin_db <= 12.0);
        assert_eq!(proposal.echo.post_speech_guard_ms, 400);
        assert!((proposal.vad.threshold_db - proposal.vad.baseline_threshold_dbfs).abs() <= 3.0);
        assert!(proposal.vad.pause_ms <= proposal.vad.speech_end_ms);
        assert!(s.gates.iter().all(|g| g.passed));
        assert!(s.gates.iter().any(|g| g.id == "snr_min"));
        assert!(s.gates.iter().any(|g| g.id == "echo_suppression_min"));
        s.mark_applying().unwrap();
        s.mark_applied(2_000);
        assert_eq!(s.phase, Phase::Applied);
        s.close();
        assert_eq!(s.phase, Phase::Idle);
    }

    #[test]
    fn echoless_wizard_skips_echo_when_aec_inactive() {
        let mut s = WizardSession::new(1_000, false, false, "mic-a", None, None);
        run_to_review(&mut s, false, 1_000);
        assert_eq!(s.phase, Phase::Review, "err={:?} eval={:?}", s.error, s.last_eval);
        let p = s.proposal.clone().unwrap();
        assert!(!p.echo.measured);
        assert!(p.phrases.added.is_empty());
        assert!(s.echo_skipped);
        assert!(!s.gates.iter().any(|g| g.id == "echo_suppression_min"));
    }

    #[test]
    fn failed_step_blocks_progress_and_retry_keeps_earlier_steps() {
        let mut s = WizardSession::new(1_000, false, true, "mic-a", None, None);
        s.begin(1_000, true, 30).unwrap();
        // too short / no frames -> fails without advancing
        s.clear_meter();
        s.meter = Some(Meter::new(30, -45.0));
        s.finalize_measure(1_100).unwrap();
        assert_eq!(s.phase, Phase::NoiseFloor);
        assert!(!s.step_passed);
        assert_eq!(s.last_eval.as_ref().unwrap().gates[0].id, "frames_min");
        assert!(s.last_eval.as_ref().unwrap().feedback[0].message.contains("Keine Mikrofonframes"));
        // proper retry
        s.retry(1_200).unwrap();
        s.begin(1_200, true, 30).unwrap();
        feed_step(&mut s, &quiet_frames(100), 1_200);
        assert_eq!(s.phase, Phase::SpeechLevel);
        // speech too quiet fails, noise measurement stays
        s.begin(1_300, true, 30).unwrap();
        feed_step(&mut s, &quiet_frames(167), 1_300);
        assert_eq!(s.phase, Phase::SpeechLevel);
        assert!(!s.step_passed);
        assert!(s.noise.is_some());
        s.retry(1_400).unwrap();
        assert!(s.noise.is_some(), "earlier measurement must stay valid");
        s.begin(1_500, true, 30).unwrap();
        feed_step(&mut s, &speech_frames(), 1_500);
        assert_eq!(s.phase, Phase::Tempo);
        // tempo with only silence fails (no tempo)
        s.begin(1_600, true, 30).unwrap();
        feed_step(&mut s, &quiet_frames(334), 1_600);
        assert_eq!(s.phase, Phase::Tempo);
        assert!(!s.step_passed);
    }

    #[test]
    fn echo_failure_keeps_phase_and_skip_echo_advances_without_echo() {
        let mut s = WizardSession::new(1_000, false, true, "mic-a", None, None);
        s.begin(1_000, true, 30).unwrap();
        feed_step(&mut s, &quiet_frames(100), 1_000);
        s.begin(1_100, true, 30).unwrap();
        feed_step(&mut s, &speech_frames(), 1_100);
        s.begin(1_200, true, 30).unwrap();
        feed_step(&mut s, &tempo_frames(), 1_200);
        s.begin(1_300, true, 30).unwrap();
        assert_eq!(s.phase, Phase::EchoCheck);
        s.begin(1_400, true, 30).unwrap();
        assert!(!s.finish_echo_probe(1_500, 1500, -18.0, -20.0, true).unwrap());
        assert_eq!(s.phase, Phase::EchoCheck);
        assert!(s.last_eval.as_ref().unwrap().feedback.iter().any(|f| !f.passed));
        s.skip_echo(1_600).unwrap();
        assert_eq!(s.phase, Phase::GateEvaluation);
        assert!(s.echo_skipped);
        s.evaluate_gates(&input(&s, 1_700)).unwrap();
        assert_eq!(s.phase, Phase::Review, "err={:?}", s.error);
        assert!(!s.proposal.clone().unwrap().echo.measured);
    }

    #[test]
    fn t_cal_05_abort_in_every_active_phase_leaves_proposal_empty() {
        for phase in [
            Phase::NoiseFloor,
            Phase::SpeechLevel,
            Phase::Tempo,
            Phase::PhraseReview,
            Phase::EchoCheck,
            Phase::GateEvaluation,
            Phase::Review,
            Phase::Failed,
        ] {
            let mut s = WizardSession::new(1_000, true, true, "mic-a", None, None);
            s.phase = phase;
            s.proposal = Some(crate::calibration::contract::tests::sample_profile());
            s.abort(5_000);
            assert_eq!(s.phase, Phase::Cancelled, "{phase:?}");
            assert!(s.proposal.is_none(), "{phase:?}");
            assert!(!s.measuring);
            s.close();
            assert_eq!(s.phase, Phase::Idle);
        }
    }

    #[test]
    fn t_cal_05_timeout_after_five_minutes_inactivity_cancels() {
        let mut s = WizardSession::new(1_000, false, true, "mic-a", None, None);
        assert_eq!(s.check_deadlines(1_000 + SESSION_TIMEOUT_MS - 1), DeadlineEvent::None);
        assert_eq!(s.check_deadlines(1_000 + SESSION_TIMEOUT_MS + 1), DeadlineEvent::SessionTimeout);
        assert_eq!(s.phase, Phase::Cancelled);
        assert_eq!(s.error.as_ref().unwrap().code, "calib_timeout");
        assert!(s.noise.is_none());
    }

    #[test]
    fn measure_deadline_and_echo_timeout_are_reported() {
        let mut s = WizardSession::new(1_000, false, true, "mic-a", None, None);
        s.begin(1_000, true, 30).unwrap();
        assert_eq!(s.check_deadlines(3_999), DeadlineEvent::None);
        assert_eq!(s.check_deadlines(4_000), DeadlineEvent::MeasureDue);
        s.finalize_measure(4_000).unwrap();
        // No frames arrived before the hard deadline: step fails, no advance.
        assert_eq!(s.phase, Phase::NoiseFloor);
        assert!(!s.step_passed);
        assert_eq!(s.last_eval.as_ref().unwrap().gates[0].id, "frames_min");

        s.phase = Phase::EchoCheck;
        s.measuring = true;
        s.echo_timeout(4_500).unwrap();
        assert_eq!(s.phase, Phase::EchoCheck);
        assert!(!s.measuring);
        assert_eq!(s.last_eval.as_ref().unwrap().gates[0].id, "echo_timeout");
    }

    #[test]
    fn device_change_fails_session_but_only_while_active() {
        let mut s = WizardSession::new(1_000, false, true, "mic-a", None, None);
        assert!(s.check_device("mic-a"));
        assert!(!s.check_device("mic-b"));
        assert_eq!(s.phase, Phase::Failed);
        assert_eq!(s.error.as_ref().unwrap().code, "device_changed");
        assert_eq!(s.failed_step, Some(Phase::NoiseFloor));
        assert_eq!(s.retry(2_000).unwrap(), Phase::NoiseFloor);
        // Retry keeps the old device binding: the engine starts a new session
        // on the new microphone instead of silently reusing old measurements.
        let mut fresh = WizardSession::new(2_100, false, true, "mic-b", None, None);
        assert!(fresh.check_device("mic-b"));
        assert!(!fresh.check_device("mic-a"));
    }

    fn level_frames(count: usize, amp_for: impl Fn(usize) -> f32) -> Vec<f32> {
        let mut seed = 77u64;
        let mut out = Vec::new();
        for i in 0..count {
            out.extend(noise_frame(&mut seed, amp_for(i), 480));
        }
        out
    }

    #[test]
    fn adaptive_noise_extends_borderline_and_requires_confirmation() {
        let mut s = WizardSession::new(1_000, true, true, "mic-a", None, None);
        s.begin(1_000, true, 30).unwrap();
        // Two steady levels ~7 dB apart: robust p90-p10 is borderline (6..9 dB).
        let borderline = |count: usize| {
            level_frames(count, |i| if i < count / 2 { 0.001 } else { 0.001 * 2.24 })
        };
        feed_step(&mut s, &borderline(100), 1_000);
        // Not finalized: measurement extended once from 3 s to 6 s.
        assert_eq!(s.phase, Phase::NoiseFloor);
        assert!(s.measuring, "borderline noise must extend to 6 s");
        assert!(s.noise_extended);
        assert_eq!(s.step_duration_target_ms, NOISE_FLOOR_MAX_MS);
        assert_eq!(s.noise_class, Some(NoiseClass::Limited));
        assert_eq!(s.check_deadlines(6_999), DeadlineEvent::None);
        assert_eq!(s.check_deadlines(7_000), DeadlineEvent::MeasureDue);
        feed_step(&mut s, &borderline(100), 7_000);
        // Still in NoiseFloor, but now with a warning instead of a hard block.
        assert_eq!(s.phase, Phase::NoiseFloor);
        assert!(!s.measuring);
        assert!(s.noise.is_none());
        assert!(s.noise_limited_summary.is_some());
        assert!(!s.step_passed);
        assert!(s.noise_eval.as_ref().unwrap().gates.iter().any(|g| g.id == "noise_stability_max" && !g.passed));
        // Explicit continue after the warning.
        s.accept_noise_warning(7_100).unwrap();
        assert_eq!(s.phase, Phase::SpeechLevel);
        assert!(s.noise_warning);
        assert!(s.noise.is_some());
        assert!(s.noise_limited_summary.is_none());
        assert!(s.noise_eval.as_ref().unwrap().passed);
        assert!(s
            .noise_eval
            .as_ref()
            .unwrap()
            .feedback
            .iter()
            .any(|f| f.gate == "noise_stability_max" && f.passed && f.message.contains("eingeschränkt geeignet")));
        // A second confirmation is rejected in the speech phase.
        assert_eq!(s.accept_noise_warning(7_200).unwrap_err().code, "calib_invalid_phase");
    }

    #[test]
    fn adaptive_noise_extends_statistical_anomaly_and_offers_warning() {
        // Strong fluctuation (two levels ~25 dB apart) without hard failure:
        // technically usable -> Limited, extended once to 6 s, then warning.
        let mut wild = WizardSession::new(1_000, false, true, "mic-a", None, None);
        wild.begin(1_000, true, 30).unwrap();
        let wild_frames = |count: usize| level_frames(count, |i| if i < count / 2 { 0.001 } else { 0.018 });
        feed_step(&mut wild, &wild_frames(100), 1_000);
        assert!(wild.measuring, "statistical anomaly must extend to 6 s");
        assert!(wild.noise_extended);
        assert_eq!(wild.noise_class, Some(NoiseClass::Limited));
        assert_eq!(wild.step_duration_target_ms, NOISE_FLOOR_MAX_MS);
        assert_eq!(wild.check_deadlines(6_999), DeadlineEvent::None);
        assert_eq!(wild.check_deadlines(7_000), DeadlineEvent::MeasureDue);
        feed_step(&mut wild, &wild_frames(100), 7_000);
        assert_eq!(wild.phase, Phase::NoiseFloor);
        assert!(!wild.measuring);
        assert!(wild.noise.is_none());
        assert!(wild.noise_limited_summary.is_some());
        assert!(!wild.step_passed);
        let sum = wild.last_noise_summary.clone().unwrap();
        assert_eq!(sum.duration_ms, 6000, "whole extended window is evaluated: {sum:?}");
        assert_eq!(sum.expected_frames, 200, "{sum:?}");
        assert_eq!(sum.received_frames, 200, "{sum:?}");
        assert_eq!(sum.missing_frames, 0, "{sum:?}");
        assert_eq!(sum.interruption_frames, 0, "relative dips are not interruptions: {sum:?}");
        assert_eq!(wild.accept_noise_warning(7_100).unwrap(), ());
        assert_eq!(wild.phase, Phase::SpeechLevel);
        assert!(wild.noise_warning);

        // One short click in otherwise steady noise: still Suitable (Stable).
        let mut click = WizardSession::new(1_000, false, true, "mic-a", None, None);
        click.begin(1_000, true, 30).unwrap();
        feed_step(&mut click, &level_frames(100, |i| if i == 50 { 0.5 } else { 0.001 }), 1_000);
        assert_eq!(click.phase, Phase::SpeechLevel, "single click must not block: {:?}", click.last_eval);
        let noise = click.noise.clone().unwrap();
        assert_eq!(noise.outlier_frames, 1);
        assert!(noise.stability_db <= 6.0, "{noise:?}");
        assert!(!click.noise_extended);
        assert_eq!(click.noise_class, Some(NoiseClass::Stable));
    }

    #[test]
    fn practical_personal_run_pattern_stays_limited_across_extension() {
        // Synthetic shape of the practical run: 6 % outliers, 3 % short relative
        // dips, no zeros/near-silent/missing/audio errors, no speech.
        let pattern = |count: usize| {
            level_frames(count, |i| {
                if i % 100 < 3 {
                    0.00004
                } else if (20..26).contains(&(i % 100)) {
                    0.005
                } else {
                    0.001
                }
            })
        };
        let mut s = WizardSession::new(1_000, false, true, "mic-a", None, None);
        s.begin(1_000, true, 30).unwrap();
        let run_id = s.measure_run_id.clone().unwrap();
        feed_step(&mut s, &pattern(100), 1_000);
        assert!(s.measuring, "borderline statistics must extend from 3 to 6 s");
        assert!(s.noise_extended);
        assert_eq!(s.measure_run_id.as_deref(), Some(run_id.as_str()), "run id spans whole extended window");
        assert_eq!(s.noise_class, Some(NoiseClass::Limited));
        feed_step(&mut s, &pattern(100), 7_000);
        assert!(!s.measuring, "no automatic second extension");
        assert_eq!(s.phase, Phase::NoiseFloor);
        let sum = s.last_noise_summary.clone().unwrap();
        assert_eq!(sum.run_id, run_id);
        assert_eq!(sum.duration_ms, 6000, "{sum:?}");
        assert_eq!(sum.received_frames, 200, "{sum:?}");
        assert_eq!(sum.missing_frames, 0, "{sum:?}");
        assert_eq!(sum.zero_frames, 0, "{sum:?}");
        assert_eq!(sum.near_silent_frames, 0, "{sum:?}");
        assert_eq!(sum.audio_errors, 0, "{sum:?}");
        assert_eq!(sum.interruption_frames, 0, "{sum:?}");
        assert_eq!(sum.quiet_frames, 6, "3 % relative dips over 200 frames: {sum:?}");
        assert!((sum.quiet_ratio - 0.03).abs() < 0.002, "{sum:?}");
        assert!((sum.outlier_ratio - 0.06).abs() < 0.002, "{sum:?}");
        assert!(sum.outlier_frames > 0, "{sum:?}");
        assert_eq!(s.noise_class, Some(NoiseClass::Limited));
        assert!(s.noise_limited_summary.is_some());
        let eval = s.noise_eval.as_ref().unwrap();
        assert!(eval.feedback.iter().any(|f| f.gate == "noise_relative_dips_max" && f.message.contains("keine technische Signalunterbrechung")));
        assert!(!eval.feedback.iter().any(|f| f.gate == "noise_interruptions_max" && !f.passed), "no technical interruption claim");
        // Explicit warning path for Limited; no warning for hard faults.
        assert!(s.noise_limited_summary.is_some());
        s.accept_noise_warning(7_100).unwrap();
        assert_eq!(s.phase, Phase::SpeechLevel);
        assert!(s.noise_warning);
        assert_eq!(s.noise.as_ref().unwrap().run_id, run_id);
    }

    fn frames_with_speech_contamination() -> Vec<f32> {
        let mut samples = Vec::new();
        let mut phase = 0.0f32;
        for i in 0..100 {
            if (56..69).contains(&i) {
                samples.extend(crate::calibration::meter::testgen::tone_frame(220.0, 0.006, 480, &mut phase));
            } else {
                let mut seed = 991u64 + i as u64;
                samples.extend(crate::calibration::meter::testgen::noise_frame(&mut seed, 0.001, 480));
            }
        }
        samples
    }

    #[test]
    fn speech_contamination_blocks_without_extension_or_warning() {
        let mut s = WizardSession::new(1_000, false, true, "mic-a", None, None);
        s.begin(1_000, true, 30).unwrap();
        let mut samples = Vec::new();
        let mut phase = 0.0f32;
        for i in 0..100 {
            if (56..69).contains(&i) {
                samples.extend(crate::calibration::meter::testgen::tone_frame(220.0, 0.006, 480, &mut phase));
            } else {
                let mut seed = 991u64 + i as u64;
                samples.extend(crate::calibration::meter::testgen::noise_frame(&mut seed, 0.001, 480));
            }
        }
        feed_step(&mut s, &samples, 1_000);
        assert!(!s.measuring, "speech contamination must not extend");
        assert!(!s.noise_extended);
        assert_eq!(s.phase, Phase::NoiseFloor);
        let sum = s.last_noise_summary.clone().unwrap();
        assert!(sum.speech_ratio > 0.10, "speech contamination must be detected: {sum:?}");
        assert_eq!(s.noise_class, Some(NoiseClass::Unsuitable));
        assert!(s.noise_limited_summary.is_none(), "no warning path for speech");
        assert_eq!(s.accept_noise_warning(1_100).unwrap_err().code, "calib_no_noise_warning");
    }

    #[test]
    fn hard_audio_errors_fail_noise_step_and_are_kept() {
        let mut s = WizardSession::new(1_000, true, true, "mic-a", None, None);
        s.begin(1_000, true, 30).unwrap();
        s.set_audio_errors(3);
        // Relative dips are statistical, but audio errors are a hard failure:
        // no extension, no warning, concrete cause in the feedback.
        let samples = level_frames(100, |i| if i < 10 { 0.00004 } else { 0.001 });
        feed_step(&mut s, &samples, 1_000);
        assert!(!s.measuring, "hard failure must not extend");
        assert!(!s.noise_extended);
        assert_eq!(s.phase, Phase::NoiseFloor);
        assert!(s.noise.is_none());
        assert!(s.noise_limited_summary.is_none());
        assert_eq!(s.noise_class, Some(NoiseClass::Unsuitable));
        let sum = s.last_noise_summary.clone().expect("summary must be kept for diagnostics");
        assert_eq!(sum.audio_errors, 3, "{sum:?}");
        assert_eq!(sum.quiet_frames, 10, "{sum:?}");
        assert_eq!(sum.zero_frames, 0, "{sum:?}");
        assert_eq!(sum.missing_frames, 0, "{sum:?}");
        assert_eq!(sum.interruption_frames, 0, "relative dips alone are no interruption: {sum:?}");
        assert!((sum.interruption_ratio - 0.0).abs() < 0.001, "{sum:?}");
        let eval = s.noise_eval.as_ref().unwrap();
        assert!(eval.feedback.iter().any(|f| f.gate == "noise_audio_errors_max" && !f.passed && f.message.contains("Audiofehler")));
        assert!(eval.feedback.iter().any(|f| f.gate == "noise_relative_dips_max" && !f.passed));
        // The retry clears the diagnostics of the failed run.
        s.retry(2_000).unwrap();
        assert!(s.last_noise_summary.is_none());
        assert_eq!(s.audio_errors, 0);
    }

    #[test]
    fn missing_frames_are_counted_for_diagnostics() {
        let mut s = WizardSession::new(1_000, false, true, "mic-a", None, None);
        s.begin(1_000, true, 30).unwrap();
        // Only 50 frames arrive before the 3 s deadline: 50 frames are missing.
        for chunk in quiet_frames(50).chunks_exact(480) {
            s.record_frame(chunk, 4_000, -45.0);
        }
        s.finalize_measure(4_000).unwrap();
        let sum = s.last_noise_summary.clone().unwrap();
        assert_eq!(sum.expected_frames, 100, "{sum:?}");
        assert_eq!(sum.received_frames, 50, "{sum:?}");
        assert_eq!(sum.missing_frames, 50, "{sum:?}");
        assert_eq!(sum.missing_ms, 1500, "{sum:?}");
        assert_eq!(sum.longest_interruption_ms, 1500, "{sum:?}");
        assert!((sum.interruption_ratio - 0.5).abs() < 0.001, "{sum:?}");
        let eval = s.noise_eval.as_ref().unwrap();
        assert!(eval.feedback.iter().any(|f| f.gate == "noise_interruptions_max" && !f.passed));
        assert!(eval.feedback.iter().any(|f| f.gate == "noise_interruption_longest_max" && !f.passed));
        assert_eq!(s.phase, Phase::NoiseFloor);
    }

    #[test]
    fn measurement_run_id_is_unique_and_stored_in_the_summary() {
        let mut s = WizardSession::new(1_000, false, true, "mic-a", None, None);
        s.begin(1_000, true, 30).unwrap();
        let first_id = s.measure_run_id.clone().expect("run id after begin");
        assert!(first_id.starts_with("measure-noise_floor-"), "{first_id}");
        for chunk in quiet_frames(100).chunks_exact(480) {
            s.record_frame(chunk, 4_000, -45.0);
        }
        s.finalize_measure(4_000).unwrap();
        let sum = s.last_noise_summary.clone().unwrap();
        assert_eq!(sum.run_id, first_id, "summary carries the run id");
        assert!(s.noise_eval.is_some(), "quality check belongs to the same run");
        // Retry of the noise step starts a new run and clears the old summary.
        s.phase = Phase::NoiseFloor;
        s.retry(5_000).unwrap();
        assert!(s.last_noise_summary.is_none());
        s.begin(5_000, true, 30).unwrap();
        let second_id = s.measure_run_id.clone().unwrap();
        assert_ne!(first_id, second_id, "each measurement run needs a new id");
    }

    #[test]
    fn gate_failure_never_reaches_review() {
        let mut s = WizardSession::new(1_000, false, true, "mic-a", None, None);
        s.begin(1_000, true, 30).unwrap();
        feed_step(&mut s, &quiet_frames(100), 1_000);
        assert_eq!(s.phase, Phase::SpeechLevel);
        s.begin(1_100, true, 30).unwrap();
        feed_step(&mut s, &speech_frames(), 1_100);
        assert_eq!(s.phase, Phase::Tempo);
        s.begin(1_150, true, 30).unwrap();
        feed_step(&mut s, &tempo_frames(), 1_150);
        assert_eq!(s.phase, Phase::PhraseReview, "tempo failed: {:?}", s.last_eval);
        // Force a failed gate into GateEvaluation to prove no Review is reachable.
        s.tempo_eval = Some(evaluate_failure("tempo_plausible", "Tempo unplausibel"));
        s.echo_skipped = true;
        s.phase = Phase::GateEvaluation;
        s.evaluate_gates(&input(&s, 1_500)).unwrap();
        assert_eq!(s.phase, Phase::Failed);
        assert_eq!(s.error.as_ref().unwrap().code, "calib_gate_not_passed");
        assert!(s.proposal.is_none());
        // Retry re-evaluates the gates instead of opening an empty Review.
        let next = s.retry(1_600).unwrap();
        assert_eq!(next, Phase::GateEvaluation);
        s.evaluate_gates(&input(&s, 1_700)).unwrap();
        assert_eq!(s.phase, Phase::Failed);
        assert!(s.proposal.is_none());
        assert!(s.mark_applying().is_err());
    }

    #[test]
    fn standard_path_keeps_all_standard_values_unchanged_and_marks_steps_skipped() {
        let mut s = WizardSession::new(1_000, true, true, "mic-a", None, None);
        s.continue_with_standard(2_000).unwrap();
        assert_eq!(s.phase, Phase::GateEvaluation);
        assert!(s.standard_path);
        s.evaluate_gates(&input(&s, 2_100)).unwrap();
        assert_eq!(s.phase, Phase::Review, "err={:?}", s.error);
        let p = s.proposal.clone().unwrap();
        p.validate().unwrap();
        assert_eq!(p.vad.threshold_db, -42.0);
        assert_eq!(p.vad.noise_margin_db, 9.0);
        assert_eq!(p.vad.speech_start_ms, 90);
        assert_eq!(p.vad.pause_ms, 400);
        assert_eq!(p.vad.speech_end_ms, 900);
        assert_eq!(p.vad.end_extension_ms, 650);
        assert_eq!(p.vad.max_end_ms, 2200);
        assert!(!p.echo.measured);
        for step in ["noise_floor", "speech_level", "tempo", "echo_check"] {
            assert!(s.skipped_steps.iter().any(|x| x == step), "missing skipped {step}: {:?}", s.skipped_steps);
        }
        assert_eq!(p.quality_gate.gates.len(), 1);
        assert_eq!(p.quality_gate.gates[0].id, "standard_values");
        assert!(p.quality_gate.passed);
    }

    #[test]
    fn steps_can_be_skipped_singly_and_reopened_without_forcing_repetition() {
        let mut s = WizardSession::new(1_000, false, true, "mic-a", None, None);
        s.standard_noise_floor_dbfs = -51.0;
        // Skip noise, measure speech against standard noise floor.
        assert_eq!(s.skip_current(1_100).unwrap(), Phase::SpeechLevel);
        s.begin(1_200, true, 30).unwrap();
        feed_step(&mut s, &speech_frames(), 1_200);
        assert_eq!(s.phase, Phase::Tempo, "err={:?}", s.last_eval);
        // Skip tempo, skip phrases, skip echo -> review keeps speech and standards.
        assert_eq!(s.skip_current(1_300).unwrap(), Phase::PhraseReview);
        assert_eq!(s.skip_current(1_400).unwrap(), Phase::EchoCheck);
        assert_eq!(s.skip_current(1_500).unwrap(), Phase::GateEvaluation);
        s.evaluate_gates(&input(&s, 1_600)).unwrap();
        assert_eq!(s.phase, Phase::Review, "err={:?}", s.error);
        let p = s.proposal.clone().unwrap();
        p.validate().unwrap();
        assert_eq!(p.vad.threshold_db, -42.0, "skipped noise keeps standard threshold");
        assert_eq!(p.vad.pause_ms, 400, "skipped tempo keeps standard pause");
        assert_eq!(s.tempo, None);
        assert!(s.speech.is_some());
        // Reopen tempo from review, keep earlier speech measurement.
        assert_eq!(s.reopen_step(Phase::Tempo, 1_700).unwrap(), Phase::Tempo);
        assert_eq!(s.phase, Phase::Tempo);
        assert!(s.speech.is_some());
        assert!(!s.skipped_steps.iter().any(|x| x == "tempo"));
        s.begin(1_800, true, 30).unwrap();
        feed_step(&mut s, &tempo_frames(), 1_800);
        assert_eq!(s.phase, Phase::PhraseReview, "tempo err={:?}", s.last_eval);
        s.skip_current(1_900).unwrap();
        s.skip_current(2_000).unwrap();
        s.evaluate_gates(&input(&s, 2_100)).unwrap();
        assert_eq!(s.phase, Phase::Review, "err={:?}", s.error);
        assert!(s.proposal.as_ref().unwrap().vad.speech_end_ms != 900 || s.proposal.as_ref().unwrap().vad.pause_ms != 400);
        // Reopen speech individually: tempo stays measured.
        s.reopen_step(Phase::SpeechLevel, 2_200).unwrap();
        assert_eq!(s.phase, Phase::SpeechLevel);
        assert!(s.speech.is_none());
        assert!(s.tempo.is_some());
        s.begin(2_300, true, 30).unwrap();
        feed_step(&mut s, &speech_frames(), 2_300);
        assert_eq!(s.phase, Phase::Tempo);
    }

    #[test]
    fn failed_measurement_can_switch_to_standard_path_without_repetition() {
        let mut s = WizardSession::new(1_000, true, true, "mic-a", None, None);
        s.begin(1_000, true, 30).unwrap();
        feed_step(&mut s, &frames_with_speech_contamination(), 1_000);
        assert_eq!(s.phase, Phase::NoiseFloor);
        assert_eq!(s.noise_class, Some(NoiseClass::Unsuitable));
        assert!(s.noise_limited_summary.is_none());
        s.continue_with_standard(1_900).unwrap();
        s.evaluate_gates(&input(&s, 2_000)).unwrap();
        assert_eq!(s.phase, Phase::Review, "err={:?}", s.error);
        let p = s.proposal.clone().unwrap();
        p.validate().unwrap();
        assert_eq!(p.vad.threshold_db, -42.0);
        assert!(s.skipped_steps.iter().any(|x| x == "noise_floor"));
        assert!(s.noise.is_none());
    }
}
