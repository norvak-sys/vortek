//! V06C-EARLY: LLM-independent acoustic test mode (RAM only).
//!
//! Each preset is a short, abortable test with a hard timeout. Playback comes
//! from real TTS (or an optional pre-computed fixture for regression runs);
//! the microphone path uses the same capture, AEC and echo guard as live
//! operation. No brain/LLM is ever contacted. The pure state machine here is
//! driven by the engine; no audio or file access happens in this module.
//!
//! V06C-EARLY adaptive diagnostics: each run has a unique run id, keeps the
//! event-time values of the decisive speech attempt (candidate decision,
//! residual/raw/reference, threshold distance) until the result is shown, and
//! stores the quiet tail values separately. The playback end reason is
//! explicit (regular playback end vs. accepted barge-in vs. timeout/abort).

use serde::{Deserialize, Serialize};

pub const ACOUSTIC_TTS_TEXT: &str =
    "Ich erkläre dir jetzt in Ruhe, wie das Wetter morgen wird und warum die Wolken am Himmel wandern.";
pub const ACOUSTIC_ECHO_TEXT: &str =
    "Der Himmel ist heute klar und blau. Diese Kontrolle läuft ohne Unterbrechung.";
pub const ACOUSTIC_TIMEOUT_MS: u32 = 15_000;
/// Cold TTS engines (Qwen3-TTS 1.7B reload) can need several seconds before the
/// first audio; preparation has its own hard limit so playback gets the full
/// `timeout_ms` window.
pub const ACOUSTIC_PREPARE_TIMEOUT_MS: u32 = 30_000;
/// After TTS playback ends the test still listens briefly for a late barge-in.
pub const ACOUSTIC_TAIL_MS: u32 = 1_200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Expected {
    Barge,
    NoBarge,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AcousticPreset {
    pub id: String,
    pub label: String,
    pub instruction: String,
    /// Text Vortek speaks through TTS.
    pub tts_text: String,
    /// Words the user says during playback (None = do not speak).
    pub cue: Option<String>,
    pub expected: Expected,
    pub timeout_ms: u32,
}

pub fn presets() -> Vec<AcousticPreset> {
    let stop = |id: &str, label: &str, cue: &str| AcousticPreset {
        id: id.to_string(),
        label: label.to_string(),
        instruction: format!("Während der Wiedergabe deutlich „{cue}“ sagen."),
        tts_text: ACOUSTIC_TTS_TEXT.to_string(),
        cue: Some(cue.to_string()),
        expected: Expected::Barge,
        timeout_ms: ACOUSTIC_TIMEOUT_MS,
    };
    vec![
        AcousticPreset {
            id: "echo_only".to_string(),
            label: "Echo-Kontrolle (nur TTS)".to_string(),
            instruction: "Nicht sprechen. Vortek liest einen Satz vor; es darf keine Unterbrechung erkannt werden.".to_string(),
            tts_text: ACOUSTIC_ECHO_TEXT.to_string(),
            cue: None,
            expected: Expected::NoBarge,
            timeout_ms: ACOUSTIC_TIMEOUT_MS,
        },
        AcousticPreset {
            id: "natural".to_string(),
            label: "Natürliche Unterbrechung".to_string(),
            instruction: "Während der Wiedergabe mit einem eigenen kurzen Satz unterbrechen, zum Beispiel „Stopp, das reicht“.".to_string(),
            tts_text: ACOUSTIC_TTS_TEXT.to_string(),
            cue: None,
            expected: Expected::Barge,
            timeout_ms: ACOUSTIC_TIMEOUT_MS,
        },
        stop("stopp", "Stopp", "Stopp"),
        stop("warte_mal", "Warte mal", "Warte mal"),
        stop("moment_mal", "Moment mal", "Moment mal"),
        stop("wait", "Wait (EN)", "Wait"),
        stop("hold_on", "Hold on (EN)", "Hold on"),
        stop("das_reicht", "Das reicht", "Das reicht"),
    ]
}

pub fn preset(id: &str) -> Option<AcousticPreset> {
    presets().into_iter().find(|p| p.id == id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcousticPhase {
    Idle,
    Preparing,
    Playing,
    Listening,
    Accepted,
    NoBarge,
    Aborted,
    Error,
}

impl AcousticPhase {
    pub fn id(&self) -> &'static str {
        match self {
            AcousticPhase::Idle => "idle",
            AcousticPhase::Preparing => "preparing",
            AcousticPhase::Playing => "playing",
            AcousticPhase::Listening => "listening",
            AcousticPhase::Accepted => "accepted",
            AcousticPhase::NoBarge => "no_barge",
            AcousticPhase::Aborted => "aborted",
            AcousticPhase::Error => "error",
        }
    }
}

/// Event-time snapshot of the most relevant speech attempt during a test.
/// No audio and no recognized text are stored here.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct AcousticCandidate {
    /// Offset from test start in ms.
    pub at_ms: u64,
    /// Echo-guard decision for this frame (e.g. suppress_echo, allow_adaptive_double_talk).
    pub decision: String,
    /// True when this attempt was accepted as barge-in.
    pub accepted: bool,
    pub residual_dbfs: f32,
    pub raw_dbfs: f32,
    pub reference_dbfs: f32,
    pub reference_active: bool,
    pub recent_reference_dbfs: f32,
    /// Lowest residual threshold that would have accepted this frame.
    pub threshold_dbfs: f32,
    /// residual - threshold (negative = distance below acceptance threshold).
    pub margin_db: f32,
    pub vad_probability: f32,
    pub tail_guard: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AcousticStatus {
    /// True while a test is running (preparing/playing/listening).
    pub active: bool,
    pub test_id: Option<String>,
    /// Unique id of this test run (events/log lines carry it).
    #[serde(default)]
    pub run_id: String,
    pub label: String,
    pub instruction: String,
    pub cue: Option<String>,
    pub expected: Option<String>,
    /// "tts" | "fixture"
    pub source: String,
    pub phase: String,
    /// "accepted" | "no_barge" | "aborted" | "error" | None while running.
    pub outcome: Option<String>,
    /// True when the outcome matches the expectation (None while running).
    pub passed: Option<bool>,
    /// Recognized barge-in words (RAM only, never logged or exported).
    pub recognized: Option<String>,
    /// Concrete German explanation of the result / current step.
    pub reason: String,
    /// Echo-guard decision at the decisive speech attempt (or last test-window frame).
    pub guard_decision: String,
    pub timeout_ms: u32,
    pub started_ms: u64,
    pub deadline_ms: u64,
    /// Total test time from start (preparation + test window).
    pub elapsed_ms: u32,
    pub playback_done: bool,
    pub fixture_available: bool,
    /// Real TTS provider/model that produced the test audio (e.g. "qwen3 / qwen17-base").
    #[serde(default)]
    pub provider: Option<String>,
    /// Event-time live values of the test window (not overwritten by the quiet tail).
    #[serde(default)]
    pub live_raw_dbfs: Option<f32>,
    #[serde(default)]
    pub live_residual_dbfs: Option<f32>,
    #[serde(default)]
    pub live_reference_dbfs: Option<f32>,
    #[serde(default)]
    pub live_reference_active: bool,
    #[serde(default)]
    pub live_vad_speech: bool,
    #[serde(default)]
    pub live_vad_probability: Option<f32>,
    // ---- V06C-EARLY adaptive diagnostics (all additive) ----
    /// Test start -> playback start (TTS preparation).
    #[serde(default)]
    pub prepare_ms: u32,
    /// Playback start -> test end (actual test window incl. tail).
    #[serde(default)]
    pub window_ms: u32,
    #[serde(default)]
    pub playing_started_ms: u64,
    #[serde(default)]
    pub playback_done_ms: u64,
    /// Length of the generated/played test audio in ms.
    #[serde(default)]
    pub played_ms: Option<u32>,
    /// "playback_end" | "barge_in" | "timeout" | "abort" | "error".
    #[serde(default)]
    pub ended_by: Option<String>,
    #[serde(default)]
    pub speech_detected: bool,
    #[serde(default)]
    pub speech_vad_max: Option<f32>,
    #[serde(default)]
    pub speech_peak_raw_dbfs: Option<f32>,
    #[serde(default)]
    pub last_candidate: Option<AcousticCandidate>,
    #[serde(default)]
    pub rejection_reason: Option<String>,
    /// Values of the last (quiet) tail frame, shown separately from live_*.
    #[serde(default)]
    pub final_raw_dbfs: Option<f32>,
    #[serde(default)]
    pub final_residual_dbfs: Option<f32>,
    #[serde(default)]
    pub final_reference_dbfs: Option<f32>,
    #[serde(default)]
    pub final_reference_active: bool,
    #[serde(default)]
    pub final_vad_speech: bool,
    #[serde(default)]
    pub final_vad_probability: Option<f32>,
    #[serde(default)]
    pub final_guard_decision: String,
}

impl AcousticStatus {
    pub fn idle(fixture_available: bool) -> Self {
        Self {
            active: false,
            test_id: None,
            run_id: String::new(),
            label: String::new(),
            instruction: String::new(),
            cue: None,
            expected: None,
            source: "tts".to_string(),
            phase: "idle".to_string(),
            outcome: None,
            passed: None,
            recognized: None,
            reason: "Bereit für einen kurzen Test.".to_string(),
            guard_decision: String::new(),
            timeout_ms: ACOUSTIC_TIMEOUT_MS,
            started_ms: 0,
            deadline_ms: 0,
            elapsed_ms: 0,
            playback_done: false,
            fixture_available,
            provider: None,
            live_raw_dbfs: None,
            live_residual_dbfs: None,
            live_reference_dbfs: None,
            live_reference_active: false,
            live_vad_speech: false,
            live_vad_probability: None,
            prepare_ms: 0,
            window_ms: 0,
            playing_started_ms: 0,
            playback_done_ms: 0,
            played_ms: None,
            ended_by: None,
            speech_detected: false,
            speech_vad_max: None,
            speech_peak_raw_dbfs: None,
            last_candidate: None,
            rejection_reason: None,
            final_raw_dbfs: None,
            final_residual_dbfs: None,
            final_reference_dbfs: None,
            final_reference_active: false,
            final_vad_speech: false,
            final_vad_probability: None,
            final_guard_decision: String::new(),
        }
    }

    fn rejection_text(&self) -> Option<String> {
        if !self.speech_detected {
            return Some("Keine Sprache während Wiedergabe oder Nachlauf erkannt – die Wiedergabe endete regulär.".to_string());
        }
        let Some(c) = self.last_candidate.as_ref() else {
            return Some("Sprache erkannt, aber kein gültiger Sprechversuch für den Echo-Guard erfasst.".to_string());
        };
        if c.accepted {
            return None;
        }
        if c.margin_db < 0.0 {
            Some(format!(
                "Sprechversuch erkannt, aber vom Echo-Guard abgelehnt ({}): Residual {:.1} dBFS liegt {:.1} dB unter der Akzeptanzschwelle von {:.1} dBFS (VAD {:.0} %, raw {:.1} dBFS{}).",
                c.decision,
                c.residual_dbfs,
                -c.margin_db,
                c.threshold_dbfs,
                c.vad_probability * 100.0,
                c.raw_dbfs,
                if c.tail_guard { ", Nachlauf-Schutz aktiv" } else { "" }
            ))
        } else {
            Some(format!(
                "Sprechversuch erkannt, aber vom Echo-Guard abgelehnt ({}): Residual {:.1} dBFS, raw {:.1} dBFS, VAD {:.0} %{}.",
                c.decision,
                c.residual_dbfs,
                c.raw_dbfs,
                c.vad_probability * 100.0,
                if c.tail_guard { ", Nachlauf-Schutz aktiv" } else { "" }
            ))
        }
    }

    fn finish(&mut self, now_ms: u64, phase: AcousticPhase, reason: &str, recognized: Option<String>, ended_by: &str) {
        self.active = false;
        self.phase = phase.id().to_string();
        self.reason = reason.to_string();
        self.recognized = recognized;
        self.ended_by = Some(ended_by.to_string());
        self.elapsed_ms = now_ms.saturating_sub(self.started_ms).min(u32::MAX as u64) as u32;
        if self.playing_started_ms >= self.started_ms && self.playing_started_ms > 0 {
            self.prepare_ms = (self.playing_started_ms - self.started_ms).min(u32::MAX as u64) as u32;
            self.window_ms = now_ms.saturating_sub(self.playing_started_ms).min(u32::MAX as u64) as u32;
        } else {
            self.prepare_ms = self.elapsed_ms;
            self.window_ms = 0;
        }
        let expected_barge = self.expected.as_deref() == Some("barge");
        match phase {
            AcousticPhase::Accepted => {
                self.outcome = Some("accepted".to_string());
                self.passed = Some(expected_barge);
                self.rejection_reason = None;
            }
            AcousticPhase::NoBarge => {
                self.outcome = Some("no_barge".to_string());
                self.passed = Some(!expected_barge);
                self.rejection_reason = self.rejection_text();
            }
            AcousticPhase::Aborted => {
                self.outcome = Some("aborted".to_string());
                self.passed = None;
            }
            AcousticPhase::Error => {
                self.outcome = Some("error".to_string());
                self.passed = None;
            }
            _ => {}
        }
    }
}

#[derive(Debug, Clone)]
pub struct AcousticRun {
    pub status: AcousticStatus,
    pub preset: AcousticPreset,
    pub tail_end_ms: Option<u64>,
}

impl AcousticRun {
    pub fn start(now_ms: u64, preset: AcousticPreset, source: &str, fixture_available: bool, run_id: impl Into<String>) -> Self {
        let status = AcousticStatus {
            active: true,
            test_id: Some(preset.id.clone()),
            run_id: run_id.into(),
            label: preset.label.clone(),
            instruction: preset.instruction.clone(),
            cue: preset.cue.clone(),
            expected: Some(match preset.expected {
                Expected::Barge => "barge".to_string(),
                Expected::NoBarge => "no_barge".to_string(),
            }),
            source: source.to_string(),
            phase: AcousticPhase::Preparing.id().to_string(),
            outcome: None,
            passed: None,
            recognized: None,
            reason: "Test wird vorbereitet …".to_string(),
            guard_decision: String::new(),
            timeout_ms: preset.timeout_ms,
            started_ms: now_ms,
            deadline_ms: now_ms + ACOUSTIC_PREPARE_TIMEOUT_MS as u64,
            elapsed_ms: 0,
            playback_done: false,
            fixture_available,
            provider: None,
            live_raw_dbfs: None,
            live_residual_dbfs: None,
            live_reference_dbfs: None,
            live_reference_active: false,
            live_vad_speech: false,
            live_vad_probability: None,
            prepare_ms: 0,
            window_ms: 0,
            playing_started_ms: 0,
            playback_done_ms: 0,
            played_ms: None,
            ended_by: None,
            speech_detected: false,
            speech_vad_max: None,
            speech_peak_raw_dbfs: None,
            last_candidate: None,
            rejection_reason: None,
            final_raw_dbfs: None,
            final_residual_dbfs: None,
            final_reference_dbfs: None,
            final_reference_active: false,
            final_vad_speech: false,
            final_vad_probability: None,
            final_guard_decision: String::new(),
        };
        Self { status, preset, tail_end_ms: None }
    }

    pub fn mark_playing(&mut self, now_ms: u64, detail: &str) {
        if self.status.active {
            self.status.phase = AcousticPhase::Playing.id().to_string();
            self.status.reason = detail.to_string();
            self.status.playing_started_ms = now_ms;
            self.status.prepare_ms = now_ms.saturating_sub(self.status.started_ms).min(u32::MAX as u64) as u32;
            self.status.window_ms = 0;
            self.status.elapsed_ms = now_ms.saturating_sub(self.status.started_ms) as u32;
            // Playback gets its own hard timeout after the preparation phase.
            self.status.deadline_ms = now_ms.saturating_add(self.preset.timeout_ms as u64);
        }
    }

    pub fn mark_listening_tail(&mut self, now_ms: u64) {
        if self.status.active {
            self.status.playback_done = true;
            self.status.playback_done_ms = now_ms;
            self.status.phase = AcousticPhase::Listening.id().to_string();
            self.status.reason = "Wiedergabe beendet – Echo-Nachlauf wird geprüft.".to_string();
            self.status.elapsed_ms = now_ms.saturating_sub(self.status.started_ms) as u32;
            if self.status.playing_started_ms >= self.status.started_ms && self.status.playing_started_ms > 0 {
                self.status.window_ms = now_ms.saturating_sub(self.status.playing_started_ms) as u32;
            }
            self.tail_end_ms = Some(now_ms.saturating_add(ACOUSTIC_TAIL_MS as u64));
            self.status.deadline_ms = now_ms.saturating_add(ACOUSTIC_TAIL_MS as u64);
        }
    }

    pub fn tail_due(&self, now_ms: u64) -> bool {
        self.status.active
            && self.status.phase == AcousticPhase::Listening.id()
            && self.tail_end_ms.map(|t| now_ms >= t).unwrap_or(false)
    }

    /// Barge-in was accepted by the echo guard.
    pub fn accept(&mut self, now_ms: u64, recognized: Option<String>) {
        let detail = match &recognized {
            Some(text) => format!("Unterbrechung akzeptiert (erkannt: „{text}“)."),
            None => "Unterbrechung akzeptiert.".to_string(),
        };
        self.status.finish(now_ms, AcousticPhase::Accepted, &detail, recognized, "barge_in");
    }

    /// Playback and tail ended without an accepted barge-in (regular end).
    pub fn finish_no_barge(&mut self, now_ms: u64) {
        let reason = match self.preset.expected {
            Expected::NoBarge => "Keine Fehlunterbrechung – Echo-Schutz hält. Wiedergabe regulär beendet.".to_string(),
            Expected::Barge => "Wiedergabe regulär beendet, keine Unterbrechung akzeptiert.".to_string(),
        };
        self.status.finish(now_ms, AcousticPhase::NoBarge, &reason, None, "playback_end");
    }

    pub fn abort(&mut self, now_ms: u64) {
        if self.status.active {
            self.status.finish(now_ms, AcousticPhase::Aborted, "Test wurde abgebrochen.", None, "abort");
        }
    }

    pub fn timeout(&mut self, now_ms: u64) {
        if self.status.active {
            self.status.finish(
                now_ms,
                AcousticPhase::Error,
                "Zeitlimit überschritten – Test wurde abgebrochen.",
                None,
                "timeout",
            );
        }
    }

    pub fn fail(&mut self, now_ms: u64, message: &str) {
        self.status.finish(now_ms, AcousticPhase::Error, message, None, "error");
    }

    pub fn timed_out(&self, now_ms: u64) -> bool {
        self.status.active && now_ms >= self.status.deadline_ms
    }

    pub fn set_provider(&mut self, provider: Option<String>) {
        self.status.provider = provider;
    }

    pub fn set_audio(&mut self, provider: Option<String>, played_ms: Option<u32>) {
        self.status.provider = provider;
        self.status.played_ms = played_ms;
    }

    pub fn update_elapsed(&mut self, now_ms: u64) {
        if self.status.active {
            self.status.elapsed_ms = now_ms.saturating_sub(self.status.started_ms).min(u32::MAX as u64) as u32;
            if self.status.playing_started_ms >= self.status.started_ms && self.status.playing_started_ms > 0 {
                self.status.prepare_ms = (self.status.playing_started_ms - self.status.started_ms).min(u32::MAX as u64) as u32;
                self.status.window_ms = now_ms.saturating_sub(self.status.playing_started_ms).min(u32::MAX as u64) as u32;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_are_complete_and_have_hard_timeouts() {
        let list = presets();
        assert!(list.len() >= 6);
        assert!(list.iter().any(|p| p.id == "echo_only" && p.expected == Expected::NoBarge));
        for p in &list {
            assert!(!p.label.trim().is_empty());
            assert!(!p.tts_text.trim().is_empty());
            assert!(p.timeout_ms >= 5_000 && p.timeout_ms <= 30_000);
            assert!(preset(&p.id).is_some());
        }
        let ids: std::collections::BTreeSet<&str> = list.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids.len(), list.len());
        for phrase in crate::calibration::phrase::STANDARD_ADDED_PHRASES {
            assert!(
                list.iter().any(|p| p.cue.as_deref() == Some(*phrase) || p.id == "natural"),
                "Preset fehlt fuer Phrase {phrase}"
            );
        }
    }

    #[test]
    fn stop_preset_accepts_and_echo_preset_reports_no_barge() {
        let mut run = AcousticRun::start(1_000, preset("stopp").unwrap(), "tts", false, "run-1");
        assert_eq!(run.status.run_id, "run-1");
        run.set_audio(Some("audio.cpp / qwen3-tts-1.7b-base-q8_0".to_string()), Some(4_800));
        run.mark_playing(1_900, "Wiedergabe läuft");
        assert!(run.status.active);
        run.accept(2_000, Some("Stopp".to_string()));
        assert!(!run.status.active);
        assert_eq!(run.status.outcome.as_deref(), Some("accepted"));
        assert_eq!(run.status.passed, Some(true));
        assert_eq!(run.status.recognized.as_deref(), Some("Stopp"));
        assert_eq!(run.status.ended_by.as_deref(), Some("barge_in"));
        assert_eq!(run.status.prepare_ms, 900);
        assert_eq!(run.status.window_ms, 100);
        assert_eq!(run.status.played_ms, Some(4_800));
        assert!(run.status.reason.contains("Stopp"));

        let mut echo = AcousticRun::start(1_000, preset("echo_only").unwrap(), "fixture", true, "run-2");
        echo.mark_playing(1_900, "Wiedergabe läuft");
        echo.mark_listening_tail(3_500);
        echo.finish_no_barge(4_700);
        assert_eq!(echo.status.outcome.as_deref(), Some("no_barge"));
        assert_eq!(echo.status.passed, Some(true));
        assert_eq!(echo.status.ended_by.as_deref(), Some("playback_end"));
        assert_eq!(echo.status.run_id, "run-2");
        assert!(echo.status.rejection_reason.as_deref().unwrap_or("").contains("Keine Sprache"));

        let mut missed = AcousticRun::start(1_000, preset("stopp").unwrap(), "tts", false, "run-3");
        missed.mark_playing(1_100, "läuft");
        missed.status.speech_detected = true;
        missed.status.last_candidate = Some(AcousticCandidate {
            at_ms: 3_800,
            decision: "suppress_echo".to_string(),
            accepted: false,
            residual_dbfs: -30.3,
            raw_dbfs: -28.2,
            reference_dbfs: -27.9,
            reference_active: true,
            recent_reference_dbfs: -19.9,
            threshold_dbfs: -30.0,
            margin_db: -0.3,
            vad_probability: 1.0,
            tail_guard: false,
        });
        missed.finish_no_barge(5_000);
        assert_eq!(missed.status.outcome.as_deref(), Some("no_barge"));
        assert_eq!(missed.status.passed, Some(false));
        assert_eq!(missed.status.ended_by.as_deref(), Some("playback_end"));
        // Event-time candidate stays untouched by the regular end.
        let cand = missed.status.last_candidate.as_ref().unwrap();
        assert_eq!(cand.decision, "suppress_echo");
        assert!((cand.margin_db + 0.3).abs() < 0.01);
        let text = missed.status.rejection_reason.clone().unwrap();
        assert!(text.contains("suppress_echo"), "{text}");
        assert!(text.contains("0,3") || text.contains("0.3"), "{text}");
        assert!(text.contains("unter der Akzeptanzschwelle"), "{text}");
    }

    #[test]
    fn abort_and_timeout_are_always_possible() {
        let mut run = AcousticRun::start(1_000, preset("stopp").unwrap(), "tts", false, "run-4");
        // Preparing has a 30 s hard limit, playback gets the preset timeout.
        assert!(!run.timed_out(30_999));
        assert!(run.timed_out(31_000));
        let mut playing = AcousticRun::start(1_000, preset("stopp").unwrap(), "tts", false, "run-5");
        playing.mark_playing(10_000, "läuft");
        assert!(!playing.timed_out(24_999));
        assert!(playing.timed_out(25_000));
        playing.mark_listening_tail(25_100);
        assert!(playing.tail_due(26_300));
        run.abort(2_000);
        assert_eq!(run.status.outcome.as_deref(), Some("aborted"));
        assert!(!run.status.active);
        assert_eq!(run.status.passed, None);
        assert_eq!(run.status.ended_by.as_deref(), Some("abort"));
        // aborting twice keeps the first result
        run.abort(2_500);
        assert_eq!(run.status.elapsed_ms, 1_000);
        let mut failed = AcousticRun::start(1_000, preset("stopp").unwrap(), "fixture", false, "run-6");
        failed.fail(1_500, "Vorberechnetes Audio fehlt.");
        assert_eq!(failed.status.outcome.as_deref(), Some("error"));
        assert_eq!(failed.status.ended_by.as_deref(), Some("error"));
        assert!(failed.status.reason.contains("fehlt"));
        let mut timed = AcousticRun::start(1_000, preset("stopp").unwrap(), "tts", false, "run-7");
        timed.mark_playing(2_000, "läuft");
        timed.timeout(17_000);
        assert_eq!(timed.status.outcome.as_deref(), Some("error"));
        assert_eq!(timed.status.ended_by.as_deref(), Some("timeout"));
        assert!(!timed.status.active);
    }
}
