use crate::config::VadSettings;

/// V06C-EARLY: optional calibration baseline. While set, the learned noise
/// floor and the effective threshold are clamped to ±`corridor_db` around
/// these reference values (plus the absolute VAD limits). Without a baseline
/// the VAD behaves exactly as before.
/// Up to this much speech an interrupting utterance counts as a short command.
const SHORT_BARGE_PHRASE_MS: u32 = 1500;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VadBaseline {
    pub threshold_db: f32,
    pub noise_floor_dbfs: f32,
    pub corridor_db: f32,
}

impl VadBaseline {
    pub fn new(threshold_db: f32, noise_floor_dbfs: f32, corridor_db: f32) -> Self {
        Self {
            threshold_db: threshold_db.clamp(-65.0, -20.0),
            noise_floor_dbfs: noise_floor_dbfs.clamp(-85.0, -25.0),
            corridor_db: corridor_db.clamp(0.5, 3.0),
        }
    }

    fn clamp_floor(&self, value: f32) -> f32 {
        value
            .clamp(self.noise_floor_dbfs - self.corridor_db, self.noise_floor_dbfs + self.corridor_db)
            .clamp(-85.0, -25.0)
    }

    fn clamp_threshold(&self, value: f32) -> f32 {
        value
            .clamp(self.threshold_db - self.corridor_db, self.threshold_db + self.corridor_db)
            .clamp(-65.0, -20.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VadEvent {
    Silence,
    SpeechStart,
    SpeechContinue,
    /// Short thinking pause inside an ongoing utterance (silence >= pause_ms but
    /// shorter than speech_end_ms). The utterance stays open.
    Pause,
    SpeechEnd,
}

#[derive(Debug, Clone, Copy)]
pub struct VadFrame {
    /// Instantaneous energy decision (used for barge-in detection).
    pub speech_candidate: bool,
    /// VAD state after this frame (speech active including hangover).
    pub in_speech: bool,
    pub event: VadEvent,
    pub probability: f32,
    pub rms_dbfs: f32,
    pub rms: f32,
}

/// Adaptive energy VAD. Zero extra runtime dependencies; 30 ms frames at 16 kHz.
///
/// V03 improvements:
/// - `Pause` events mark short thinking pauses (350 ms default) without ending
///   the utterance; only a longer silence (`speech_end_ms`, 750 ms default)
///   finalizes the turn.
/// - The noise floor adapts faster downwards and slower upwards so steady
///   background noise does not trigger speech while short noise bursts are
///   rejected by `speech_start_ms`.
///
/// V04C improvements:
/// - Optional spectral noise gate: a candidate frame must have most energy in
///   the speech band (120–4500 Hz) and must not be flat broadband noise.
/// - Adaptive endpointing: after a thinking pause, the final silence window is
///   extended (up to `max_end_ms`) so sentences are not cut off prematurely.
pub struct EnergyVad {
    threshold_db: f32,
    noise_margin_db: f32,
    frame_ms: u32,
    speech_start_frames: u32,
    speech_end_frames: u32,
    pause_frames: u32,
    max_speech_frames: u32,
    noise_gate: bool,
    adaptive_endpoint: bool,
    extension_frames: u32,
    max_end_frames: u32,
    /// V06B-HF04: shorter silence endpoint after a barge-in trigger.
    endpoint_override_frames: Option<u32>,
    noise_floor_db: f32,
    candidate_run: u32,
    silence_run: u32,
    pause_emitted: bool,
    pause_seen: bool,
    in_speech: bool,
    speech_frames: u32,
    had_speech: bool,
    /// V06C-EARLY: optional calibration baseline (None = legacy behaviour).
    baseline: Option<VadBaseline>,
    /// V06C-EARLY: set when the measured environment leaves the ±3 dB corridor.
    drifted: bool,
}

impl EnergyVad {
    pub fn from_settings(settings: &VadSettings, frame_ms: u32) -> Self {
        let frame_ms = frame_ms.max(10);
        let ms_to_frames = |ms: u32| ((ms + frame_ms - 1) / frame_ms).max(1);
        Self {
            threshold_db: settings.threshold_db,
            noise_margin_db: settings.noise_margin_db,
            frame_ms,
            speech_start_frames: ms_to_frames(settings.speech_start_ms),
            speech_end_frames: ms_to_frames(settings.speech_end_ms),
            pause_frames: ms_to_frames(settings.pause_ms),
            max_speech_frames: ((settings.max_speech_ms / frame_ms).max(1)),
            noise_gate: settings.noise_gate,
            adaptive_endpoint: settings.adaptive_endpoint,
            extension_frames: ms_to_frames(settings.end_extension_ms),
            max_end_frames: ms_to_frames(settings.max_end_ms.max(settings.speech_end_ms)),
            endpoint_override_frames: None,
            noise_floor_db: -60.0,
            candidate_run: 0,
            silence_run: 0,
            pause_emitted: false,
            pause_seen: false,
            in_speech: false,
            speech_frames: 0,
            had_speech: false,
            baseline: None,
            drifted: false,
        }
    }

    pub fn reset(&mut self) {
        self.noise_floor_db = match self.baseline {
            Some(b) => b.noise_floor_dbfs,
            None => -60.0,
        };
        self.endpoint_override_frames = None;
        self.candidate_run = 0;
        self.silence_run = 0;
        self.pause_emitted = false;
        self.pause_seen = false;
        self.in_speech = false;
        self.speech_frames = 0;
        self.had_speech = false;
    }

    /// Reset per-utterance flags but keep the learned noise floor.
    pub fn reset_utterance(&mut self) {
        self.endpoint_override_frames = None;
        self.candidate_run = 0;
        self.silence_run = 0;
        self.pause_emitted = false;
        self.pause_seen = false;
        self.in_speech = false;
        self.speech_frames = 0;
        self.had_speech = false;
    }

    pub fn had_speech(&self) -> bool {
        self.had_speech
    }

    pub fn in_speech(&self) -> bool {
        self.in_speech
    }

    pub fn frame_ms(&self) -> u32 {
        self.frame_ms
    }

    pub fn noise_floor_db(&self) -> f32 {
        self.noise_floor_db
    }

    /// V06C-EARLY: install a calibration baseline (floor + threshold clamp).
    pub fn apply_baseline(&mut self, baseline: VadBaseline) {
        self.baseline = Some(baseline);
        self.noise_floor_db = baseline.noise_floor_dbfs;
        self.drifted = false;
        self.reset_utterance();
    }

    /// V06C-EARLY: remove the baseline and return to legacy behaviour.
    pub fn reset_baseline(&mut self) {
        self.baseline = None;
        self.drifted = false;
        self.noise_floor_db = -60.0;
        self.reset_utterance();
    }

    pub fn baseline(&self) -> Option<VadBaseline> {
        self.baseline
    }

    pub fn drifted(&self) -> bool {
        self.drifted
    }

    /// V06B-HF04: override the final silence endpoint for the current
    /// utterance. Used after a barge-in trigger so the short interrupting
    /// command finalizes quickly instead of waiting for the long adaptive
    /// sentence endpoint.
    pub fn set_endpoint_override_ms(&mut self, ms: u32) {
        let frames = ((ms.max(1) + self.frame_ms - 1) / self.frame_ms).max(1);
        self.endpoint_override_frames = Some(frames);
    }

    pub fn endpoint_override_ms(&self) -> Option<u32> {
        self.endpoint_override_frames.map(|f| f * self.frame_ms)
    }

    /// V06B-HF04: after a barge-in trigger, VAD must be in the speech state
    /// even if the accepted evidence came from the classic AEC residual
    /// comparison without a VAD speech start. Otherwise the short barge-in
    /// endpoint would never emit SpeechEnd on the following silence.
    pub fn force_speech_active(&mut self) {
        // Reset all per-utterance counters even when the VAD is already in
        // speech: a barge-in starts a fresh short command and must not inherit
        // a nearly exhausted max_speech_ms counter from a long preceding
        // capture (which would end the barge command immediately).
        self.in_speech = true;
        self.had_speech = true;
        self.candidate_run = 0;
        self.silence_run = 0;
        self.pause_emitted = false;
        self.pause_seen = false;
        self.speech_frames = 1;
    }

    /// V06B-HF04: after a long empty transcript, lift the noise floor so the
    /// same steady noise bed does not immediately open new speech segments.
    pub fn learn_noise_from_empty(&mut self, rms_dbfs: f32) -> f32 {
        let raw = (rms_dbfs - 8.0).clamp(-85.0, -25.0);
        let target = match self.baseline {
            Some(b) => {
                if (raw - b.noise_floor_dbfs).abs() > b.corridor_db + 1e-4 {
                    self.drifted = true;
                }
                b.clamp_floor(raw)
            }
            None => raw,
        };
        if target > self.noise_floor_db {
            self.noise_floor_db = target;
        }
        if let Some(b) = self.baseline {
            self.noise_floor_db = b.clamp_floor(self.noise_floor_db);
        }
        self.noise_floor_db
    }

    pub fn threshold_db(&self) -> f32 {
        let raw = (self.noise_floor_db + self.noise_margin_db).max(self.threshold_db);
        match self.baseline {
            Some(b) => b.clamp_threshold(raw),
            None => raw,
        }
    }

    fn effective_end_frames(&self) -> u32 {
        // The short barge-in endpoint is for short commands ("Stopp"). A longer sentence
        // gets the normal pause tolerance so that it is not cut in the middle.
        let voiced_ms = self.speech_frames.saturating_sub(self.silence_run) * self.frame_ms;
        if let Some(frames) = self
            .endpoint_override_frames
            .filter(|_| voiced_ms <= SHORT_BARGE_PHRASE_MS)
        {
            frames
        } else if self.adaptive_endpoint && self.pause_seen {
            (self.speech_end_frames + self.extension_frames).min(self.max_end_frames)
        } else {
            self.speech_end_frames
        }
    }

    pub fn process(&mut self, frame: &[f32]) -> VadFrame {
        if frame.is_empty() {
            return VadFrame {
                speech_candidate: false,
                in_speech: self.in_speech,
                event: VadEvent::Silence,
                probability: 0.0,
                rms_dbfs: -100.0,
                rms: 0.0,
            };
        }
        let sum_sq: f64 = frame.iter().map(|s| (*s as f64) * (*s as f64)).sum();
        let rms = (sum_sq / frame.len() as f64).sqrt() as f32;
        let rms_dbfs = if rms > 1e-6 { 20.0 * rms.log10() } else { -100.0 };
        let threshold = self.threshold_db();
        let energy_candidate = rms_dbfs > threshold;
        let candidate = if energy_candidate && self.noise_gate {
            speech_likeness(frame, self.frame_ms)
        } else {
            energy_candidate
        };

        if !self.in_speech && !energy_candidate {
            // Adapt to steady background noise, clamped to a sane range.
            // Faster when the floor is quieter than the room (noise appeared),
            // slower when it drops (avoid chasing speech tails).
            let raw_target = rms_dbfs.clamp(-85.0, -25.0);
            let target = match self.baseline {
                Some(b) => {
                    if (raw_target - b.noise_floor_dbfs).abs() > b.corridor_db + 1e-4 {
                        self.drifted = true;
                    }
                    b.clamp_floor(raw_target)
                }
                None => raw_target,
            };
            let rate = if target > self.noise_floor_db { 0.08 } else { 0.03 };
            self.noise_floor_db += (target - self.noise_floor_db) * rate;
            if let Some(b) = self.baseline {
                self.noise_floor_db = b.clamp_floor(self.noise_floor_db);
            }
        }

        let probability = if candidate {
            (((rms_dbfs - threshold) / 18.0) + 0.35).clamp(0.35, 1.0)
        } else {
            ((rms_dbfs - (threshold - 12.0)) / 12.0).clamp(0.0, 0.34)
        };

        let mut event = VadEvent::Silence;
        if !self.in_speech {
            if candidate {
                self.candidate_run += 1;
            } else {
                self.candidate_run = 0;
            }
            if self.candidate_run >= self.speech_start_frames {
                self.in_speech = true;
                self.had_speech = true;
                self.silence_run = 0;
                self.pause_emitted = false;
                self.pause_seen = false;
                self.speech_frames = self.candidate_run;
                self.candidate_run = 0;
                event = VadEvent::SpeechStart;
            }
        } else {
            self.speech_frames += 1;
            if candidate {
                self.silence_run = 0;
                self.pause_emitted = false;
                self.pause_seen = false;
            } else {
                self.silence_run += 1;
            }
            let end_frames = self.effective_end_frames();
            if self.silence_run >= end_frames {
                self.in_speech = false;
                self.speech_frames = 0;
                self.silence_run = 0;
                self.pause_emitted = false;
                self.pause_seen = false;
                event = VadEvent::SpeechEnd;
            } else if self.speech_frames >= self.max_speech_frames {
                self.in_speech = false;
                self.speech_frames = 0;
                self.silence_run = 0;
                self.candidate_run = 0;
                self.pause_emitted = false;
                self.pause_seen = false;
                event = VadEvent::SpeechEnd;
            } else if self.silence_run >= self.pause_frames
                && self.pause_frames < self.speech_end_frames
                && !self.pause_emitted
            {
                self.pause_emitted = true;
                self.pause_seen = self.adaptive_endpoint;
                event = VadEvent::Pause;
            } else {
                event = VadEvent::SpeechContinue;
            }
        }

        VadFrame {
            speech_candidate: candidate,
            in_speech: self.in_speech,
            event,
            probability,
            rms_dbfs,
            rms,
        }
    }
}

/// Lightweight spectral check for speech-like frames. It rejects steady
/// low-frequency rumble and flat broadband noise (fan/white noise) while
/// accepting voiced tones and speech-like harmonic frames.
pub fn speech_likeness(frame: &[f32], frame_ms: u32) -> bool {
    use rustfft::{num_complex::Complex32, FftPlanner};

    let n = frame.len().next_power_of_two().max(256);
    let mut buffer: Vec<Complex32> = vec![Complex32::new(0.0, 0.0); n];
    for (i, s) in frame.iter().enumerate().take(n) {
        // Hann window reduces leakage so harmonics stay compact.
        let w = 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / (frame.len().max(2) - 1) as f32).cos();
        buffer[i] = Complex32::new(*s * w, 0.0);
    }
    let mut planner = FftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(n);
    fft.process(&mut buffer);
    let sample_rate = if frame.is_empty() {
        16_000.0
    } else {
        frame.len() as f32 * 1000.0 / frame_ms.max(1) as f32
    };
    let bin_hz = sample_rate / n as f32;
    let mut total = 0.0_f64;
    let mut speech_band = 0.0_f64;
    let mut log_sum = 0.0_f64;
    let mut lin_sum = 0.0_f64;
    let mut bins = 0usize;
    for (i, value) in buffer.iter().enumerate().skip(1).take(n / 2) {
        let hz = i as f32 * bin_hz;
        if hz > 8000.0 {
            break;
        }
        let p = (value.re * value.re + value.im * value.im) as f64;
        total += p;
        if (120.0..=4500.0).contains(&hz) {
            speech_band += p;
        }
        if (80.0..=4500.0).contains(&hz) {
            log_sum += (p + 1e-12).ln();
            lin_sum += p;
            bins += 1;
        }
    }
    if total <= 1e-12 || bins == 0 {
        return false;
    }
    let band_ratio = speech_band / total;
    let flatness = if lin_sum > 1e-12 {
        (((log_sum / bins as f64).exp()) / (lin_sum / bins as f64)) as f32
    } else {
        1.0
    };
    band_ratio >= 0.55 && flatness <= 0.45
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::VadSettings;
    use std::f32::consts::PI;

    fn tone_frame(amp: f32) -> Vec<f32> {
        (0..480)
            .map(|i| (2.0 * PI * 220.0 * i as f32 / 16_000.0).sin() * amp)
            .collect()
    }

    fn white_noise_frame(amp: f32, seed: u32) -> Vec<f32> {
        let mut x = seed;
        (0..480)
            .map(|_| {
                // simple deterministic LCG
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                let v = ((x >> 8) as f32 / 16_777_216.0) * 2.0 - 1.0;
                v * amp
            })
            .collect()
    }

    fn rumble_frame(amp: f32) -> Vec<f32> {
        (0..480)
            .map(|i| (2.0 * PI * 45.0 * i as f32 / 16_000.0).sin() * amp)
            .collect()
    }

    fn silence_frame() -> Vec<f32> {
        vec![0.0; 480]
    }

    #[test]
    fn detects_speech_start_and_end() {
        let mut vad = EnergyVad::from_settings(&VadSettings::default(), 30);
        let mut events = Vec::new();
        for _ in 0..5 {
            events.push(vad.process(&tone_frame(0.25)).event);
        }
        assert!(vad.in_speech());
        assert!(vad.had_speech());
        assert!(events.contains(&VadEvent::SpeechStart));
        let mut ended = false;
        for _ in 0..40 {
            let f = vad.process(&silence_frame());
            if f.event == VadEvent::SpeechEnd {
                ended = true;
                break;
            }
        }
        assert!(ended);
        assert!(!vad.in_speech());
    }

    #[test]
    fn silence_never_triggers_speech() {
        let mut vad = EnergyVad::from_settings(&VadSettings::default(), 30);
        for _ in 0..100 {
            let f = vad.process(&silence_frame());
            assert!(!f.speech_candidate);
            assert_eq!(f.event, VadEvent::Silence);
        }
        assert!(!vad.had_speech());
    }

    #[test]
    fn quiet_background_is_learned_but_noise_burst_is_not_speech() {
        let mut vad = EnergyVad::from_settings(&VadSettings::default(), 30);
        // Steady low-level noise around -60 dBFS.
        let bg = tone_frame(0.001);
        for _ in 0..60 {
            let f = vad.process(&bg);
            assert!(!f.in_speech, "background triggered speech: {:?}", f);
        }
        // A single loud click is shorter than speech_start_ms (90 ms -> 3 frames).
        let f = vad.process(&tone_frame(0.3));
        assert!(f.speech_candidate);
        assert!(!f.in_speech);
    }

    #[test]
    fn noise_gate_rejects_white_noise_and_rumble_but_accepts_voiced_tone() {
        assert!(!speech_likeness(&white_noise_frame(0.3, 42), 30));
        assert!(!speech_likeness(&rumble_frame(0.3), 30));
        assert!(speech_likeness(&tone_frame(0.3), 30));
        let mut vad = EnergyVad::from_settings(&VadSettings::default(), 30);
        for i in 0..20 {
            let f = vad.process(&white_noise_frame(0.3, 100 + i));
            assert!(!f.in_speech, "white noise triggered speech");
        }
        assert!(!vad.had_speech());
    }

    #[test]
    fn max_speech_forces_end() {
        let mut settings = VadSettings::default();
        settings.max_speech_ms = 180;
        settings.speech_end_ms = 900;
        let mut vad = EnergyVad::from_settings(&settings, 30);
        let mut ended = false;
        for _ in 0..20 {
            let f = vad.process(&tone_frame(0.25));
            if f.event == VadEvent::SpeechEnd {
                ended = true;
                break;
            }
        }
        assert!(ended);
    }

    #[test]
    fn short_thinking_pause_does_not_end_utterance() {
        let mut settings = VadSettings::default();
        settings.speech_end_ms = 750;
        settings.pause_ms = 300;
        settings.adaptive_endpoint = false;
        let mut vad = EnergyVad::from_settings(&settings, 30);
        for _ in 0..6 {
            vad.process(&tone_frame(0.25));
        }
        assert!(vad.in_speech());
        let mut saw_pause = false;
        let mut saw_end = false;
        // 12 frames silence = 360 ms: past pause (300 ms), below speech_end (750 ms).
        for _ in 0..12 {
            let f = vad.process(&silence_frame());
            if f.event == VadEvent::Pause {
                saw_pause = true;
            }
            if f.event == VadEvent::SpeechEnd {
                saw_end = true;
            }
        }
        assert!(saw_pause, "Pause-Event fehlt");
        assert!(!saw_end, "kurze Denkpause darf die Aeusserung nicht beenden");
        assert!(vad.in_speech(), "VAD bleibt nach Denkpause im Sprechzustand");
        // Speech resumes after pause.
        let resumed = vad.process(&tone_frame(0.25));
        assert_eq!(resumed.event, VadEvent::SpeechContinue);
        // Long silence ends the utterance.
        let mut ended = false;
        for _ in 0..30 {
            if vad.process(&silence_frame()).event == VadEvent::SpeechEnd {
                ended = true;
                break;
            }
        }
        assert!(ended);
    }

    #[test]
    fn adaptive_endpoint_extends_silence_after_thinking_pause() {
        let mut settings = VadSettings::default();
        settings.speech_end_ms = 750;
        settings.pause_ms = 300;
        settings.adaptive_endpoint = true;
        settings.end_extension_ms = 600;
        settings.max_end_ms = 2000;
        let mut vad = EnergyVad::from_settings(&settings, 30);
        for _ in 0..6 {
            vad.process(&tone_frame(0.25));
        }
        let mut saw_pause = false;
        for _ in 0..12 {
            if vad.process(&silence_frame()).event == VadEvent::Pause {
                saw_pause = true;
            }
        }
        assert!(saw_pause);
        assert!(vad.in_speech());
        // Resume speech, then final silence: pause-based extension still applies
        // once the next thinking pause begins, so finalize is later than 750 ms.
        vad.process(&tone_frame(0.25));
        let mut ended_at = None;
        for i in 0..45 {
            let f = vad.process(&silence_frame());
            if f.event == VadEvent::SpeechEnd && ended_at.is_none() {
                ended_at = Some((i + 1) * 30);
            }
        }
        let ended_at = ended_at.expect("SpeechEnd fehlt");
        assert!(
            ended_at > 750,
            "adaptive Endpunktierung muss nach Denkpause verlaengern (war {ended_at} ms)"
        );
        assert!(ended_at <= 2000);
    }

    #[test]
    fn pause_event_is_emitted_only_once_per_pause() {
        let mut settings = VadSettings::default();
        settings.speech_end_ms = 900;
        settings.pause_ms = 300;
        settings.adaptive_endpoint = false;
        let mut vad = EnergyVad::from_settings(&settings, 30);
        for _ in 0..6 {
            vad.process(&tone_frame(0.25));
        }
        let mut pauses = 0;
        for _ in 0..20 {
            if vad.process(&silence_frame()).event == VadEvent::Pause {
                pauses += 1;
            }
        }
        assert_eq!(pauses, 1);
    }

    #[test]
    fn hf04_barge_endpoint_override_shortens_final_silence() {
        let mut settings = VadSettings::default();
        settings.speech_end_ms = 900;
        settings.pause_ms = 300;
        settings.adaptive_endpoint = true;
        settings.end_extension_ms = 650;
        settings.max_end_ms = 2200;
        let mut vad = EnergyVad::from_settings(&settings, 30);
        for _ in 0..8 {
            vad.process(&tone_frame(0.25));
        }
        assert!(vad.in_speech());
        vad.set_endpoint_override_ms(600);
        assert_eq!(vad.endpoint_override_ms(), Some(600));
        let mut ended_at = None;
        for i in 0..30 {
            let f = vad.process(&silence_frame());
            if f.event == VadEvent::SpeechEnd {
                ended_at = Some((i + 1) * 30);
                break;
            }
        }
        assert_eq!(ended_at, Some(600), "Barge-in-Endpunkt muss nach 600 ms enden");
        vad.reset_utterance();
        assert_eq!(vad.endpoint_override_ms(), None, "Override muss nach der Äußerung zurückgesetzt sein");
        // Even without a prior VAD speech start, a barge-in must finalize after
        // the short endpoint.
        vad.speech_frames = 400;
        vad.force_speech_active();
        assert_eq!(vad.speech_frames, 1, "Barge-in muss die Zaehler zuruecksetzen");
        vad.set_endpoint_override_ms(600);
        let mut forced_end = None;
        for i in 0..30 {
            if vad.process(&silence_frame()).event == VadEvent::SpeechEnd {
                forced_end = Some((i + 1) * 30);
                break;
            }
        }
        assert_eq!(forced_end, Some(600));
    }

    #[test]
    fn long_sentence_after_barge_in_is_not_cut_at_the_short_endpoint() {
        let mut settings = VadSettings::default();
        settings.speech_end_ms = 900;
        let mut vad = EnergyVad::from_settings(&settings, 30);
        vad.force_speech_active();
        vad.set_endpoint_override_ms(600);
        for _ in 0..70 {
            vad.process(&tone_frame(0.25));
        }
        // A 750 ms thinking pause inside a long sentence keeps the utterance open.
        for _ in 0..25 {
            assert_ne!(vad.process(&silence_frame()).event, VadEvent::SpeechEnd);
        }
        assert!(vad.in_speech());
    }

    #[test]
    fn hf04_learn_noise_from_empty_lifts_floor() {
        let mut vad = EnergyVad::from_settings(&VadSettings::default(), 30);
        let before = vad.noise_floor_db();
        let after = vad.learn_noise_from_empty(-18.0);
        assert!((after - (-26.0)).abs() < 0.01, "Floor nach leerem Langtranskript: {after}");
        assert!(after > before);
        assert!(vad.threshold_db() > -18.0, "Schwelle muss über dem RMS des Fehltriggers liegen");
        // A quiet empty capture must never lower the learned floor.
        let stable = vad.learn_noise_from_empty(-90.0);
        assert!((stable - after).abs() < 0.01);
        // Steady noise at about -20 dBFS must no longer open a speech segment.
        let noise = tone_frame(0.14);
        for _ in 0..20 {
            let f = vad.process(&noise);
            assert!(!f.in_speech, "Rauschbett nach Lernen wieder als Sprache erkannt: {:?}", f);
        }
    }

    // ---------------------------------------------------- V06C-EARLY baseline
    fn noise_frame(amp: f32, seed: &mut u64) -> Vec<f32> {
        (0..480)
            .map(|_| {
                *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let r = ((*seed >> 33) as f32 / (1u64 << 31) as f32) - 1.0;
                r * amp
            })
            .collect()
    }

    #[test]
    fn t_cal_13_baseline_clamps_upward_and_downward_drift() {
        let settings = VadSettings { threshold_db: -45.0, noise_margin_db: 9.0, ..VadSettings::default() };
        let baseline = VadBaseline::new(-45.0, -54.0, 3.0);
        let mut vad = EnergyVad::from_settings(&settings, 30);
        vad.apply_baseline(baseline);
        assert!((vad.noise_floor_db() - (-54.0)).abs() < 0.01);
        assert_eq!(vad.threshold_db(), -45.0);
        assert!(!vad.drifted());

        // +5 dB louder room: floor must stop at baseline + 3 dB (-51), threshold at -42.
        let mut seed = 21u64;
        for _ in 0..400 {
            let f = noise_frame(0.0069, &mut seed); // ~ -48 dBFS RMS
            vad.process(&f);
        }
        assert!(vad.noise_floor_db() <= -50.9, "floor escaped corridor: {}", vad.noise_floor_db());
        assert!(vad.noise_floor_db() >= -51.1, "floor did not adapt: {}", vad.noise_floor_db());
        assert!(vad.threshold_db() <= -41.9 && vad.threshold_db() >= -45.1, "threshold {}", vad.threshold_db());
        assert!(vad.drifted(), "drift flag must be set on boundary contact");

        // -5 dB quieter room: floor stops at baseline - 3 dB (-57), drift flag set.
        let mut vad = EnergyVad::from_settings(&settings, 30);
        vad.apply_baseline(VadBaseline::new(-45.0, -54.0, 3.0));
        let mut seed = 5u64;
        for _ in 0..800 {
            let f = noise_frame(0.0009, &mut seed); // ~ -65 dBFS RMS
            vad.process(&f);
        }
        assert!(vad.noise_floor_db() >= -57.1, "floor escaped downward: {}", vad.noise_floor_db());
        assert!(vad.threshold_db() >= -48.1 && vad.threshold_db() <= -41.9, "threshold {}", vad.threshold_db());
        assert!(vad.drifted());
    }

    #[test]
    fn t_cal_13_learn_noise_from_empty_stays_in_corridor() {
        let settings = VadSettings { threshold_db: -45.0, noise_margin_db: 9.0, ..VadSettings::default() };
        let mut vad = EnergyVad::from_settings(&settings, 30);
        vad.apply_baseline(VadBaseline::new(-45.0, -54.0, 3.0));
        let floor = vad.learn_noise_from_empty(-30.0);
        assert!((floor - (-51.0)).abs() < 0.01, "floor {floor}");
        assert!(vad.drifted());
        assert!(vad.threshold_db() <= -41.9, "threshold {}", vad.threshold_db());
        // A quiet empty transcript must not pull the floor below the baseline.
        let floor = vad.learn_noise_from_empty(-90.0);
        assert!((floor - (-51.0)).abs() < 0.01, "floor {floor}");

        vad.reset_baseline();
        assert!(vad.baseline().is_none());
        assert!(!vad.drifted());
        assert!((vad.noise_floor_db() - (-60.0)).abs() < 0.01);
    }

    #[test]
    fn t_cal_13_legacy_behaviour_without_baseline_is_unchanged() {
        let settings = VadSettings { threshold_db: -45.0, noise_margin_db: 9.0, ..VadSettings::default() };
        let mut vad = EnergyVad::from_settings(&settings, 30);
        assert!(vad.baseline().is_none());
        let mut seed = 5u64;
        for _ in 0..800 {
            vad.process(&noise_frame(0.0009, &mut seed));
        }
        assert!(!vad.drifted());
        assert!(vad.noise_floor_db() < -57.0, "legacy floor must adapt below -57: {}", vad.noise_floor_db());
        assert_eq!(vad.threshold_db(), -45.0);
        let floor = vad.learn_noise_from_empty(-30.0);
        assert!((floor - (-38.0)).abs() < 0.01, "legacy learn floor {floor}");
        assert!(!vad.drifted());
        assert!((vad.threshold_db() - (-29.0)).abs() < 0.01, "legacy threshold {}", vad.threshold_db());
    }
}
