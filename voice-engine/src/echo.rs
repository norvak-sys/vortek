//! V05B-HF02: reference-based acoustic echo cancellation and barge-in gating.
//!
//! Engine: pure-Rust port of WebRTC AEC3 (`aec3` crate, MIT OR BSD-3-Clause).
//! All processing runs at 16 kHz mono in 10 ms frames. The telephony engine's
//! 30 ms capture frames are split internally into three 10 ms frames. The
//! render reference is the exact playback PCM (after output gain) queued in
//! playback order; it is consumed at real-time capture cadence so render and
//! capture stay aligned across output-buffer latency. AEC3 estimates the
//! residual delay (up to roughly 500 ms) itself.
//!
//! This module never claims acoustic measurements it did not make. `erle_db`
//! and `erl_db` come from AEC3; `echo_suppression_db` is the frame-level
//! before/after RMS ratio of this pipeline; `measured_suppression_db` is the
//! cumulative ratio while a playback reference is active.

use crate::audio::StreamResampler;
use crate::config::VoiceSettings;
use aec3::api::config::EchoCanceller3Config;
use aec3::api::control::EchoControl;
use aec3::audio_processing::aec3::echo_canceller3::EchoCanceller3;
use aec3::audio_processing::audio_buffer::AudioBuffer;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

pub const ECHO_ENGINE: &str = "webrtc-aec3-pure-rust";
const AEC_RATE: u32 = 16_000;
const AEC_FRAME_SAMPLES: usize = 160; // 10 ms at 16 kHz
const MAX_PENDING_RENDER_SAMPLES: usize = AEC_RATE as usize * 2; // 2 s safety cap
// WebRTC AEC3 (pure-Rust port) uses int16-scale float samples internally
// (filter gate 20_075_344, delay estimator 32767 scale). Ferrum audio is
// normalized to [-1, 1], so convert at the AEC boundary and back after.
const AEC_SCALE: f32 = 32768.0;
const AEC_INV_SCALE: f32 = 1.0 / AEC_SCALE;
// Stay below AEC3's 32700 saturation detector so normal near-full-scale
// speech does not flag continuous microphone saturation.
const AEC_INPUT_LIMIT: f32 = 32000.0;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EchoInfo {
    /// Resolved echo path mode: "headset" | "speaker" | "off".
    pub mode: String,
    pub guard_db: f32,
    /// Active processor: "webrtc-aec3-pure-rust" or "bypass".
    #[serde(default)]
    pub engine: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub half_duplex: bool,
    #[serde(default)]
    pub half_duplex_engaged: bool,
    #[serde(default)]
    pub residual_margin_db: f32,
    /// idle | reference | cancelling | double_talk | half_duplex | tail | off
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub reference_active: bool,
    #[serde(default)]
    pub reference_dbfs: f32,
    #[serde(default)]
    pub mic_dbfs: f32,
    #[serde(default)]
    pub residual_dbfs: f32,
    /// Frame-level before/after RMS reduction in dB (last processed frame).
    #[serde(default)]
    pub echo_suppression_db: f64,
    /// Cumulative before/after RMS reduction while a reference was active.
    #[serde(default)]
    pub measured_suppression_db: f64,
    /// AEC3 residual echo return loss enhancement estimate in dB.
    #[serde(default)]
    pub erle_db: f64,
    /// AEC3 echo return loss estimate in dB.
    #[serde(default)]
    pub erl_db: f64,
    /// AEC3 estimated capture-to-render delay in ms.
    #[serde(default)]
    pub delay_ms: i32,
    #[serde(default)]
    pub near_end_suspected: bool,
    /// allow | suppress_echo | half_duplex | allow_no_reference | bypass
    #[serde(default)]
    pub last_decision: String,
    #[serde(default)]
    pub accepted_barge_ins: u64,
    #[serde(default)]
    pub rejected_barge_ins: u64,
    #[serde(default)]
    pub processed_frames: u64,
    #[serde(default)]
    pub measured_frames: u64,
    /// Measured DSP wall time per 30 ms capture frame (µs), engine CPU.
    #[serde(default)]
    pub processing_us_avg: f64,
    #[serde(default)]
    pub processing_us_max: f64,
}

impl EchoInfo {
    pub fn initial(settings: &VoiceSettings, resolved_mode: &str) -> Self {
        Self {
            mode: resolved_mode.to_string(),
            guard_db: settings.echo_guard_db,
            engine: if settings.echo_cancellation && resolved_mode != "off" {
                ECHO_ENGINE.to_string()
            } else {
                "bypass".to_string()
            },
            enabled: settings.echo_cancellation && resolved_mode != "off",
            half_duplex: settings.echo_half_duplex,
            half_duplex_engaged: false,
            residual_margin_db: settings.echo_residual_margin_db,
            state: if settings.echo_cancellation && resolved_mode != "off" {
                "idle".to_string()
            } else {
                "off".to_string()
            },
            reference_active: false,
            reference_dbfs: -100.0,
            mic_dbfs: -100.0,
            residual_dbfs: -100.0,
            echo_suppression_db: 0.0,
            measured_suppression_db: 0.0,
            erle_db: 0.0,
            erl_db: 0.0,
            delay_ms: 0,
            near_end_suspected: false,
            last_decision: "bypass".to_string(),
            accepted_barge_ins: 0,
            rejected_barge_ins: 0,
            processed_frames: 0,
            measured_frames: 0,
            processing_us_avg: 0.0,
            processing_us_max: 0.0,
        }
    }
}

/// Result of processing one 30 ms microphone frame.
#[derive(Debug, Clone)]
pub struct EchoFrame {
    pub clean: Vec<f32>,
    /// V06B-HF02: playback reference PCM consumed by AEC for this capture
    /// frame (16 kHz mono, aligned to `clean`/raw capture timeline; may contain
    /// zeros when no render sample was queued). Empty when bypassed.
    pub reference: Vec<f32>,
    pub raw_dbfs: f32,
    pub residual_dbfs: f32,
    pub reference_dbfs: f32,
    pub echo_suppression_db: f64,
    pub reference_active: bool,
    pub near_end_suspected: bool,
    pub bypassed: bool,
}

/// SAFETY: `EchoCanceller3` is pure Rust owned DSP state without thread-local or
/// global shared references (verified in aec3 0.5.0: only tests/other graph
/// modules use Rc/RefCell). The crate's internal `Box<dyn BlockProcessorBackend>`
/// omits a `Send` bound, so the type is not auto-`Send`. We only ever access the
/// wrapper while holding `EchoCore`'s mutex (one thread at a time), so moving it
/// between executor threads is sound.
struct SendEchoCanceller(EchoCanceller3);
unsafe impl Send for SendEchoCanceller {}

struct EchoCore {
    enabled: bool,
    mode: String,
    margin_db: f32,
    canceller: SendEchoCanceller,
    render_buf: AudioBuffer,
    capture_buf: AudioBuffer,
    pending_render: VecDeque<f32>,
    render_rate: u32,
    render_resampler: StreamResampler,
    raw_energy: f64,
    residual_energy: f64,
    measured_frames: u64,
}

impl EchoCore {
    fn new(enabled: bool, mode: &str, margin_db: f32) -> Self {
        Self {
            enabled,
            mode: mode.to_string(),
            margin_db,
            canceller: SendEchoCanceller(EchoCanceller3::new(EchoCanceller3Config::default(), AEC_RATE as i32, 1, 1)),
            render_buf: AudioBuffer::from_sample_rates(
                AEC_RATE as usize, 1, AEC_RATE as usize, 1, AEC_RATE as usize,
            ),
            capture_buf: AudioBuffer::from_sample_rates(
                AEC_RATE as usize, 1, AEC_RATE as usize, 1, AEC_RATE as usize,
            ),
            pending_render: VecDeque::with_capacity(AEC_RATE as usize),
            render_rate: 0,
            render_resampler: StreamResampler::new(AEC_RATE, AEC_RATE),
            raw_energy: 0.0,
            residual_energy: 0.0,
            measured_frames: 0,
        }
    }

    fn reset(&mut self) {
        self.canceller = SendEchoCanceller(EchoCanceller3::new(EchoCanceller3Config::default(), AEC_RATE as i32, 1, 1));
        self.pending_render.clear();
        self.render_rate = 0;
        self.raw_energy = 0.0;
        self.residual_energy = 0.0;
        self.measured_frames = 0;
    }
}

pub struct EchoRuntime {
    core: Mutex<EchoCore>,
    info: Mutex<EchoInfo>,
    accepted: AtomicU64,
    rejected: AtomicU64,
    processed_frames: AtomicU64,
    processing_us_total: AtomicU64,
    processing_us_max: AtomicU64,
}

fn rms_dbfs(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return -100.0;
    }
    let sum_sq: f64 = samples.iter().map(|s| (*s as f64) * (*s as f64)).sum();
    let rms = (sum_sq / samples.len() as f64).sqrt() as f32;
    if rms > 1e-6 {
        20.0 * rms.log10()
    } else {
        -100.0
    }
}

impl EchoRuntime {
    pub fn new(settings: &VoiceSettings, resolved_mode: &str) -> Self {
        let enabled = settings.echo_cancellation && resolved_mode != "off";
        Self {
            core: Mutex::new(EchoCore::new(enabled, resolved_mode, settings.echo_residual_margin_db)),
            info: Mutex::new(EchoInfo::initial(settings, resolved_mode)),
            accepted: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            processed_frames: AtomicU64::new(0),
            processing_us_total: AtomicU64::new(0),
            processing_us_max: AtomicU64::new(0),
        }
    }

    pub fn apply_settings(&self, settings: &VoiceSettings, resolved_mode: &str) {
        let enabled = settings.echo_cancellation && resolved_mode != "off";
        if let Ok(mut core) = self.core.lock() {
            let changed = core.enabled != enabled || core.mode != resolved_mode;
            core.enabled = enabled;
            core.mode = resolved_mode.to_string();
            core.margin_db = settings.echo_residual_margin_db;
            if changed {
                core.pending_render.clear();
            }
            if !enabled {
                core.pending_render.clear();
            }
        }
        if let Ok(mut info) = self.info.lock() {
            info.mode = resolved_mode.to_string();
            info.guard_db = settings.echo_guard_db;
            info.enabled = enabled;
            info.engine = if enabled { ECHO_ENGINE.to_string() } else { "bypass".to_string() };
            info.half_duplex = settings.echo_half_duplex;
            info.residual_margin_db = settings.echo_residual_margin_db;
            if !enabled {
                info.state = "off".to_string();
                info.reference_active = false;
            }
        }
    }

    /// Rebuild the adaptive filter after a device change / echo-path change.
    pub fn reset_adaptive(&self) {
        if let Ok(mut core) = self.core.lock() {
            core.reset();
        }
        if let Ok(mut info) = self.info.lock() {
            info.reference_active = false;
            info.reference_dbfs = -100.0;
            info.mic_dbfs = -100.0;
            info.residual_dbfs = -100.0;
            info.echo_suppression_db = 0.0;
            info.measured_suppression_db = 0.0;
            info.erle_db = 0.0;
            info.erl_db = 0.0;
            info.delay_ms = 0;
            info.near_end_suspected = false;
            info.measured_frames = 0;
            info.state = if info.enabled { "idle".to_string() } else { "off".to_string() };
        }
    }

    /// Queue playback PCM as far-end reference. The input must be exactly the
    /// samples handed to the output sink (after output gain) in playback order.
    pub fn push_render(&self, samples: &[f32], sample_rate: u32) {
        if samples.is_empty() || sample_rate == 0 {
            return;
        }
        let Ok(mut core) = self.core.lock() else {
            return;
        };
        if !core.enabled {
            return;
        }
        // Stateful resampling across 30 ms playback slices: stateless
        // per-slice resampling breaks phase continuity at slice boundaries and
        // destroys echo correlation with the continuous acoustic capture.
        if core.render_rate != sample_rate {
            core.render_rate = sample_rate;
            core.render_resampler = StreamResampler::new(sample_rate, AEC_RATE);
        }
        let resampled = core.render_resampler.push(samples);
        core.pending_render.extend(resampled);
        if core.pending_render.len() > MAX_PENDING_RENDER_SAMPLES {
            let excess = core.pending_render.len() - MAX_PENDING_RENDER_SAMPLES;
            core.pending_render.drain(..excess);
        }
    }

    /// Playback ended or was interrupted: drop queued reference that will
    /// never become audible. The adaptive filter state is kept.
    pub fn stop_playback(&self) {
        if let Ok(mut core) = self.core.lock() {
            core.pending_render.clear();
            core.render_rate = 0;
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.info.lock().map(|i| i.enabled).unwrap_or(false)
    }

    pub fn half_duplex_enabled(&self) -> bool {
        self.info.lock().map(|i| i.half_duplex).unwrap_or(false)
    }

    pub fn mode(&self) -> String {
        self.info.lock().map(|i| i.mode.clone()).unwrap_or_else(|_| "off".to_string())
    }

    /// Process one 30 ms microphone frame (16 kHz mono) through AEC3.
    pub fn process_capture(&self, frame: &[f32]) -> EchoFrame {
        let started = Instant::now();
        let raw = frame;
        let mut clean = Vec::with_capacity(raw.len());
        let mut reference_pcm: Vec<f32> = Vec::with_capacity(raw.len());
        let mut ref_sum_sq = 0.0_f64;
        let mut ref_count = 0usize;
        let mut bypassed = false;
        let margin_db: f32;
        let mode: String;
        let mut metrics_erle = 0.0_f64;
        let mut metrics_erl = 0.0_f64;
        let mut metrics_delay = 0i32;
        let mut measured_suppression_db = 0.0_f64;

        {
            let Ok(mut guard) = self.core.lock() else {
                return EchoFrame {
                    clean: raw.to_vec(),
                    reference: Vec::new(),
                    raw_dbfs: rms_dbfs(raw),
                    residual_dbfs: rms_dbfs(raw),
                    reference_dbfs: -100.0,
                    echo_suppression_db: 0.0,
                    reference_active: false,
                    near_end_suspected: true,
                    bypassed: true,
                };
            };
            let core = &mut *guard;
            mode = core.mode.clone();
            margin_db = core.margin_db;
            if !core.enabled {
                bypassed = true;
                clean.extend_from_slice(raw);
            } else {
                // Feed complete 10 ms AEC3 frames. Missing samples at a partial
                // tail are zero-padded; the next capture frame continues cleanly.
                let mut offset = 0usize;
                while offset < raw.len() {
                    let end = (offset + AEC_FRAME_SAMPLES).min(raw.len());
                    let mut render_frame = [0.0_f32; AEC_FRAME_SAMPLES];
                    for slot in render_frame.iter_mut() {
                        if let Some(sample) = core.pending_render.pop_front() {
                            *slot = (sample * AEC_SCALE).clamp(-AEC_INPUT_LIMIT, AEC_INPUT_LIMIT);
                            reference_pcm.push(sample);
                            ref_sum_sq += (sample as f64) * (sample as f64);
                        } else {
                            reference_pcm.push(0.0);
                            ref_sum_sq += 0.0;
                        }
                        ref_count += 1;
                    }
                    {
                        let render_ch = core.render_buf.channel_mut(0);
                        render_ch[..AEC_FRAME_SAMPLES].copy_from_slice(&render_frame);
                    }
                    core.canceller.0.analyze_render(&mut core.render_buf);

                    {
                        let capture_ch = core.capture_buf.channel_mut(0);
                        for (i, slot) in capture_ch.iter_mut().enumerate() {
                            let sample = raw.get(offset + i).copied().unwrap_or(0.0);
                            *slot = (sample * AEC_SCALE).clamp(-AEC_INPUT_LIMIT, AEC_INPUT_LIMIT);
                        }
                    }
                    core.canceller.0.analyze_capture(&mut core.capture_buf);
                    core.canceller.0.process_capture(&mut core.capture_buf, false);
                    {
                        let out = core.capture_buf.channel(0);
                        let count = end - offset;
                        for sample in &out[..count.min(AEC_FRAME_SAMPLES)] {
                            clean.push(*sample * AEC_INV_SCALE);
                        }
                    }
                    offset = end;
                }
                let m = core.canceller.0.metrics();
                metrics_erle = if m.echo_return_loss_enhancement.is_finite() {
                    m.echo_return_loss_enhancement
                } else {
                    0.0
                };
                metrics_erl = if m.echo_return_loss.is_finite() {
                    m.echo_return_loss
                } else {
                    0.0
                };
                metrics_delay = m.delay_ms;
            }
        }

        let raw_dbfs = rms_dbfs(raw);
        let residual_dbfs = rms_dbfs(&clean);
        let reference_dbfs = if ref_count > 0 {
            let rms = (ref_sum_sq / ref_count as f64).sqrt() as f32;
            if rms > 1e-6 { 20.0 * rms.log10() } else { -100.0 }
        } else {
            -100.0
        };
        let reference_active = !bypassed && reference_dbfs > -75.0;
        let echo_suppression_db = if !bypassed && raw_dbfs > -70.0 && residual_dbfs > -100.0 {
            (raw_dbfs - residual_dbfs) as f64
        } else {
            0.0
        };
        let near_end_suspected = !reference_active
            || residual_dbfs >= reference_dbfs + margin_db;

        if !bypassed {
            if let Ok(mut core) = self.core.lock() {
                // Auswertung nur fuer Echo-Frames ohne vermutetes Nahsprechen,
                // damit Nutzerrede den kumulativen Echo-Daempfungswert nicht
                // verfaelscht.
                if reference_active && raw_dbfs > -70.0 && !near_end_suspected {
                    let raw_rms = 10.0_f32.powf(raw_dbfs / 20.0) as f64;
                    let res_rms = if residual_dbfs > -100.0 {
                        10.0_f32.powf(residual_dbfs / 20.0) as f64
                    } else {
                        0.0
                    };
                    core.raw_energy += raw_rms * raw_rms;
                    core.residual_energy += res_rms * res_rms;
                    core.measured_frames += 1;
                }
                measured_suppression_db = if core.raw_energy > 1e-12 && core.residual_energy > 1e-12 {
                    10.0 * (core.raw_energy / core.residual_energy).log10()
                } else {
                    0.0
                };
            }
        }

        let elapsed_us = started.elapsed().as_secs_f64() * 1_000_000.0;
        let processed = self.processed_frames.fetch_add(1, Ordering::Relaxed) + 1;
        let total_us = self
            .processing_us_total
            .fetch_add(elapsed_us as u64, Ordering::Relaxed)
            + elapsed_us as u64;
        let mut prev_max = self.processing_us_max.load(Ordering::Relaxed);
        while elapsed_us as u64 > prev_max {
            match self.processing_us_max.compare_exchange_weak(
                prev_max,
                elapsed_us as u64,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(v) => prev_max = v,
            }
        }
        let processed_us = self.processed_frames.load(Ordering::Relaxed).max(1);

        if let Ok(mut info) = self.info.lock() {
            info.processed_frames = processed;
            info.processing_us_avg = total_us as f64 / processed_us as f64;
            info.processing_us_max = self.processing_us_max.load(Ordering::Relaxed) as f64;
            info.accepted_barge_ins = self.accepted.load(Ordering::Relaxed);
            info.rejected_barge_ins = self.rejected.load(Ordering::Relaxed);
            info.mode = mode.clone();
            if bypassed {
                info.state = "off".to_string();
                info.reference_active = false;
                info.engine = "bypass".to_string();
                info.enabled = false;
            } else {
                info.engine = ECHO_ENGINE.to_string();
                info.enabled = true;
                info.reference_active = reference_active;
                info.reference_dbfs = reference_dbfs;
                info.mic_dbfs = raw_dbfs;
                info.residual_dbfs = residual_dbfs;
                info.echo_suppression_db = echo_suppression_db;
                info.measured_suppression_db = measured_suppression_db;
                info.erle_db = metrics_erle;
                info.erl_db = metrics_erl;
                info.delay_ms = metrics_delay;
                info.near_end_suspected = near_end_suspected;
                info.residual_margin_db = margin_db;
                info.measured_frames = self
                    .core
                    .lock()
                    .map(|c| c.measured_frames)
                    .unwrap_or(0);
                info.state = if info.half_duplex && reference_active {
                    "half_duplex".to_string()
                } else if reference_active && near_end_suspected {
                    "double_talk".to_string()
                } else if reference_active {
                    "cancelling".to_string()
                } else {
                    "idle".to_string()
                };
            }
        }

        if bypassed {
            reference_pcm.clear();
        }
        EchoFrame {
            clean,
            reference: reference_pcm,
            raw_dbfs,
            residual_dbfs,
            reference_dbfs,
            echo_suppression_db,
            reference_active,
            near_end_suspected,
            bypassed,
        }
    }

    /// Reset historical decision counters when the user explicitly changes
    /// echo settings (live UI toggle) so the display reflects the new mode.
    pub fn clear_decision_counters(&self) {
        self.accepted.store(0, Ordering::Relaxed);
        self.rejected.store(0, Ordering::Relaxed);
        if let Ok(mut info) = self.info.lock() {
            info.accepted_barge_ins = 0;
            info.rejected_barge_ins = 0;
        }
    }

    pub fn note_decision(&self, decision: &str) {
        if let Ok(mut info) = self.info.lock() {
            info.last_decision = decision.to_string();
        }
    }

    pub fn note_accepted_barge_in(&self) {
        let n = self.accepted.fetch_add(1, Ordering::Relaxed) + 1;
        if let Ok(mut info) = self.info.lock() {
            info.accepted_barge_ins = n;
        }
    }

    pub fn note_rejected_barge_in(&self) {
        let n = self.rejected.fetch_add(1, Ordering::Relaxed) + 1;
        if let Ok(mut info) = self.info.lock() {
            info.rejected_barge_ins = n;
        }
    }

    pub fn set_half_duplex_engaged(&self, engaged: bool) {
        if let Ok(mut info) = self.info.lock() {
            info.half_duplex_engaged = engaged;
            if engaged {
                info.state = "half_duplex".to_string();
            }
        }
    }

    pub fn snapshot(&self) -> EchoInfo {
        let mut info = self
            .info
            .lock()
            .map(|i| i.clone())
            .unwrap_or_else(|_| EchoInfo::initial(&VoiceSettings::default(), "off"));
        info.accepted_barge_ins = self.accepted.load(Ordering::Relaxed);
        info.rejected_barge_ins = self.rejected.load(Ordering::Relaxed);
        info
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pseudo_speech(len: usize, seed: u32) -> Vec<f32> {
        // Deterministic sum of voice-band tones with syllable-like envelope.
        let mut out = Vec::with_capacity(len);
        let mut state = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        for i in 0..len {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = ((state >> 8) as f32 / 16_777_215.0) - 0.5;
            let t = i as f32 / AEC_RATE as f32;
            let env = 0.55 + 0.45 * (2.0 * std::f32::consts::PI * 3.0 * t).sin();
            out.push(env * (0.25 * (2.0 * std::f32::consts::PI * 180.0 * t).sin()
                + 0.18 * (2.0 * std::f32::consts::PI * 430.0 * t).sin()
                + 0.10 * (2.0 * std::f32::consts::PI * 910.0 * t).sin()
                + 0.05 * noise));
        }
        out
    }

    #[test]
    fn offline_echo_path_reduction() {
        let mut settings = VoiceSettings::default();
        settings.echo_mode = "headset".into();
        let rt = EchoRuntime::new(&settings, "headset");
        let render = pseudo_speech(AEC_RATE as usize * 4, 7);
        let gain = 10.0_f32.powf(-12.0 / 20.0);
        let delay_frames = 2usize; // 60 ms at 16 kHz / 480 samples
        let frame_len = 480usize;
        let total = render.len() / frame_len;
        let zero = vec![0.0_f32; frame_len];
        let mut raw_energy = 0.0_f64;
        let mut res_energy = 0.0_f64;
        for i in 0..total {
            let r = &render[i * frame_len..(i + 1) * frame_len];
            rt.push_render(r, AEC_RATE);
            let src = if i >= delay_frames { &render[(i - delay_frames) * frame_len..(i - delay_frames + 1) * frame_len] } else { &zero };
            let frame: Vec<f32> = src.iter().map(|s| s * gain).collect();
            let out = rt.process_capture(&frame);
            let raw_e: f64 = frame.iter().map(|s| (*s as f64) * (*s as f64)).sum();
            let res_e: f64 = out.clean.iter().map(|s| (*s as f64) * (*s as f64)).sum();
            if i >= total - 30 {
                raw_energy += raw_e;
                res_energy += res_e;
            }
        }
        let overall = 10.0 * (raw_energy / res_energy.max(1e-12)).log10();
        eprintln!("last-0.9s aggregate suppression: {overall:.2} dB");
        assert!(overall > 6.0, "AEC suppression too low: {overall:.2} dB");
    }

    #[test]
    fn offline_double_talk_preserves_near_end() {
        let mut settings = VoiceSettings::default();
        settings.echo_mode = "headset".into();
        let rt = EchoRuntime::new(&settings, "headset");
        let render = pseudo_speech(AEC_RATE as usize * 6, 9);
        let gain = 10.0_f32.powf(-12.0 / 20.0);
        let delay_frames = 2usize;
        let frame_len = 480usize;
        let total = render.len() / frame_len;
        let zero = vec![0.0_f32; frame_len];
        let mut res_energy = 0.0_f64;
        let mut near_energy = 0.0_f64;
        for i in 0..total {
            let r = &render[i * frame_len..(i + 1) * frame_len];
            rt.push_render(r, AEC_RATE);
            let src = if i >= delay_frames {
                &render[(i - delay_frames) * frame_len..(i - delay_frames + 1) * frame_len]
            } else {
                &zero
            };
            let local = i as f32 / AEC_RATE as f32;
            let double_talk = i >= 70 && i < 130;
            let frame: Vec<f32> = src
                .iter()
                .enumerate()
                .map(|(k, s)| {
                    let echo = *s * gain;
                    if double_talk {
                        let t = local + k as f32 / AEC_RATE as f32;
                        echo + (2.0 * std::f32::consts::PI * 220.0 * t).sin() * 0.35
                    } else {
                        echo
                    }
                })
                .collect();
            let out = rt.process_capture(&frame);
            if double_talk {
                // Estimate near-end preservation from residual vs raw level.
                let re: f64 = out.clean.iter().map(|s| (*s as f64) * (*s as f64)).sum();
                let ne: f64 = frame.iter().map(|s| (*s as f64) * (*s as f64)).sum();
                res_energy += re;
                near_energy += ne;
            }
        }
        let ratio_db = 10.0 * (res_energy / near_energy.max(1e-12)).log10();
        assert!(ratio_db > -6.0, "AEC suppressed near-end speech too much: {ratio_db:.2} dB");
    }

    /// Offline DSP cost and suppression on 10 s of synthetic speech-like audio
    /// (16 kHz mono, 30 ms capture frames, 60 ms echo delay, -12 dB coupling).
    #[test]
    fn offline_echo_processing_cost() {
        let mut settings = VoiceSettings::default();
        settings.echo_mode = "headset".into();
        let rt = EchoRuntime::new(&settings, "headset");
        let seconds = 10usize;
        let frame_len = 480usize;
        let total = AEC_RATE as usize * seconds / frame_len;
        let render = pseudo_speech(total * frame_len, 11);
        let gain = 10.0_f32.powf(-12.0 / 20.0);
        let delay_frames = 2usize;
        let zero = vec![0.0_f32; frame_len];
        let mut raw_energy = 0.0_f64;
        let mut res_energy = 0.0_f64;
        let started = Instant::now();
        for i in 0..total {
            let r = &render[i * frame_len..(i + 1) * frame_len];
            rt.push_render(r, AEC_RATE);
            let src = if i >= delay_frames {
                &render[(i - delay_frames) * frame_len..(i - delay_frames + 1) * frame_len]
            } else {
                &zero
            };
            let frame: Vec<f32> = src.iter().map(|s| s * gain).collect();
            let out = rt.process_capture(&frame);
            if i >= total - 60 {
                raw_energy += frame.iter().map(|s| (*s as f64) * (*s as f64)).sum::<f64>();
                res_energy += out.clean.iter().map(|s| (*s as f64) * (*s as f64)).sum::<f64>();
            }
        }
        let wall_ms = started.elapsed().as_secs_f64() * 1000.0;
        let snap = rt.snapshot();
        let suppression_db = 10.0 * (raw_energy / res_energy.max(1e-12)).log10();
        let realtime_fraction = wall_ms / (seconds as f64 * 1000.0);
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("ergebnisse")
            .join("v05b")
            .join("hf02");
        let write_evidence = !cfg!(debug_assertions) || std::env::var("HF02_WRITE_EVIDENCE").is_ok();
        let evidence = serde_json::json!({
            "stage": "after-fix",
            "test": "offline_echo_processing_cost",
            "audio_seconds": seconds,
            "frames": total,
            "frame_ms": 30,
            "echo_delay_ms": 60,
            "echo_path_attenuation_db": -12.0,
            "wall_ms": wall_ms,
            "processing_us_avg": snap.processing_us_avg,
            "processing_us_max": snap.processing_us_max,
            "realtime_fraction": realtime_fraction,
            "suppression_db_last_1_8s": suppression_db,
            "measured_suppression_db": snap.measured_suppression_db,
            "erle_db": snap.erle_db,
            "erl_db": snap.erl_db,
            "delay_ms": snap.delay_ms,
            "build_profile": if cfg!(debug_assertions) { "debug" } else { "release" },
            "note": "Gemessen auf der Engine-CPU mit synthetischem 16-kHz-Signal; kein echtes Audio-Geraet."
        });
        if write_evidence {
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::fs::write(
                dir.join("echo-processing.json"),
                serde_json::to_string_pretty(&evidence).unwrap(),
            );
        }
        assert!(suppression_db > 6.0, "AEC suppression too low: {suppression_db:.2} dB");
        assert!(realtime_fraction < 0.8, "AEC DSP cost too high: RTF {realtime_fraction:.3}");
    }
}
