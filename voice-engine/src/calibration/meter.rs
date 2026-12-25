//! V06C-EARLY: deterministic level, noise, speech and tempo meter.
//!
//! The meter only keeps aggregated numbers in RAM for the current wizard
//! step. It never stores raw audio. All values are computed from the
//! microphone signal (after AEC, as delivered to the VAD path) and are
//! deterministic for the same frame sequence.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const SPEECH_OFFSET_DB: f32 = 10.0;
pub const MIN_PAUSE_MS: u32 = 150;
pub const MAX_PAUSE_MS: u32 = 4_000;
pub const SYLLABLE_MIN_SPACING_MS: u32 = 100;
pub const SYLLABLE_MIN_PROMINENCE_DB: f32 = 2.0;

pub fn round1(value: f32) -> f32 {
    (value * 10.0).round() / 10.0
}

/// V06C signal integrity: diagnostic numerical floor. It is a numeric
/// lower bound, not a claim about the real level; true digital zeros are
/// tracked separately via the all-zero frame flag.
pub const DIAG_FLOOR_DBFS: f32 = -140.0;
/// Frames below this level count as absolutely silent / possibly suppressed.
pub const SILENCE_MAX_DBFS: f32 = -120.0;
/// Experimental: share of absolutely silent frames (digital silence or
/// near-silent < -120 dBFS) that fails the independent silence criterion.
pub const NOISE_SILENCE_RATIO_MAX: f32 = 0.30;
/// Active reference is only meaningful with enough non-silent frames.
pub const NOISE_ACTIVE_MIN_FRAMES: usize = 5;
pub const NOISE_ACTIVE_MIN_RATIO: f32 = 0.20;

pub fn frame_rms_dbfs(frame: &[f32]) -> f32 {
    if frame.is_empty() {
        return DIAG_FLOOR_DBFS;
    }
    let sum_sq: f64 = frame.iter().map(|s| (*s as f64) * (*s as f64)).sum();
    let rms = (sum_sq / frame.len() as f64).sqrt() as f32;
    if rms > 0.0 {
        (20.0 * rms.log10()).max(DIAG_FLOOR_DBFS)
    } else {
        DIAG_FLOOR_DBFS
    }
}

fn percentile(sorted: &[u32], p: f32) -> u32 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = ((p * sorted.len() as f32).ceil() as usize).clamp(1, sorted.len());
    sorted[rank - 1]
}

fn median_f32(values: &[f32]) -> f32 {
    if values.is_empty() {
        return DIAG_FLOOR_DBFS;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        (sorted[mid - 1] + sorted[mid]) / 2.0
    }
}

fn percentile_f32(sorted: &[f32], p: f32) -> f32 {
    if sorted.is_empty() {
        return DIAG_FLOOR_DBFS;
    }
    let rank = ((p * sorted.len() as f32).ceil() as usize).clamp(1, sorted.len());
    sorted[rank - 1]
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LiveReading {
    pub frame_db: f32,
    pub peak_dbfs: f32,
    pub noise_ref_dbfs: f32,
    pub threshold_db: f32,
    pub voiced: bool,
    pub speech_active: bool,
    pub elapsed_ms: u32,
    pub speech_ratio: f32,
    pub clipping: bool,
    /// V06C signal integrity: raw microphone level before AEC (optional).
    #[serde(default)]
    pub pre_aec_dbfs: Option<f32>,
    #[serde(default)]
    pub post_aec_dbfs: Option<f32>,
    #[serde(default)]
    pub pre_post_delta_db: Option<f32>,
    #[serde(default)]
    pub dropouts: u32,
}

/// Experimental: a 30 ms frame this far above the median frame level counts as
/// an outlier (kept visible; percentiles keep it from dominating the metric).
pub const NOISE_OUTLIER_EXCESS_DB: f32 = 12.0;
/// Experimental: a non-zero frame this far below the median counts as a quiet
/// dropout frame (signal interruption), not as normal room noise.
pub const NOISE_DROPOUT_REL_DB: f32 = 15.0;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct NoiseSummary {
    pub duration_ms: u32,
    pub noise_floor_dbfs: f32,
    /// Robust noise stability: p90 - p10 of the 30 ms frame levels (dB).
    /// Replaces the former max-min range of 270 ms block means.
    pub stability_db: f32,
    /// Diagnostic only: old max-min range of 270 ms block means (dB).
    #[serde(default)]
    pub block_range_db: f32,
    /// Number of 30 ms frames above median + NOISE_OUTLIER_EXCESS_DB.
    #[serde(default)]
    pub outlier_frames: u32,
    #[serde(default)]
    pub outlier_ratio: f32,
    /// Highest frame level above the median (0 when no outlier).
    #[serde(default)]
    pub outlier_excess_db: f32,
    /// Share of speech-like frames (above median + 10 dB and voiced).
    #[serde(default)]
    pub speech_ratio: f32,
    pub peak_dbfs: f32,
    pub clipping_ratio: f32,
    // ---- V06C signal integrity diagnostics (aggregates only, no audio) ----
    /// Unique id of this measurement run (status, gates and logs).
    #[serde(default)]
    pub run_id: String,
    /// Frame-level percentiles of ALL received frames (30 ms) down to the
    /// diagnostic floor DIAG_FLOOR_DBFS (-140 dBFS, numeric lower bound).
    #[serde(default)]
    pub p10_dbfs: f32,
    #[serde(default)]
    pub p50_dbfs: f32,
    #[serde(default)]
    pub p90_dbfs: f32,
    /// Number of received frames whose level hit the numeric floor.
    #[serde(default)]
    pub frames_at_floor: u32,
    /// Robust active reference (frames >= SILENCE_MAX_DBFS): count, share,
    /// median, percentiles and whether the reference is meaningful at all.
    #[serde(default)]
    pub active_frames: u32,
    #[serde(default)]
    pub active_ratio: f32,
    #[serde(default)]
    pub active_median_dbfs: f32,
    #[serde(default)]
    pub active_reference_valid: bool,
    #[serde(default)]
    pub active_p10_dbfs: f32,
    #[serde(default)]
    pub active_p90_dbfs: f32,
    /// Absolutely silent frames = true digital zeros + near-silent (< -120 dBFS).
    #[serde(default)]
    pub silent_frames: u32,
    #[serde(default)]
    pub silent_ratio: f32,
    #[serde(default)]
    pub silent_ms: u32,
    #[serde(default)]
    pub longest_silent_ms: u32,
    /// Non-zero frames below SILENCE_MAX_DBFS (e.g. dither rest level).
    #[serde(default)]
    pub near_silent_frames: u32,
    #[serde(default)]
    pub near_silent_ratio: f32,
    #[serde(default)]
    pub near_silent_ms: u32,
    /// Time-synchronised pre-AEC (raw) vs post-AEC (clean) levels.
    #[serde(default)]
    pub pre_aec_p50_dbfs: f32,
    #[serde(default)]
    pub post_aec_p50_dbfs: f32,
    #[serde(default)]
    pub pre_post_delta_mean_db: f32,
    #[serde(default)]
    pub pre_post_delta_min_db: f32,
    #[serde(default)]
    pub pre_post_delta_max_db: f32,
    /// Received vs expected frames of the measurement window.
    #[serde(default)]
    pub expected_frames: u32,
    #[serde(default)]
    pub received_frames: u32,
    #[serde(default)]
    pub missing_frames: u32,
    #[serde(default)]
    pub missing_ms: u32,
    /// Frames with artificial zero values (all samples exactly 0.0).
    #[serde(default)]
    pub zero_frames: u32,
    #[serde(default)]
    pub zero_ratio: f32,
    #[serde(default)]
    pub zero_ms: u32,
    /// Relative level dips: active non-zero frames >= -120 dBFS that are far
    /// below the robust active median. Statistical level anomalies, never
    /// technical interruptions. Only meaningful when active_reference_valid.
    #[serde(default)]
    pub quiet_frames: u32,
    #[serde(default)]
    pub quiet_ratio: f32,
    #[serde(default)]
    pub quiet_ms: u32,
    /// Received dropouts = zero + quiet frames.
    #[serde(default)]
    pub dropout_frames: u32,
    #[serde(default)]
    pub dropout_ratio: f32,
    #[serde(default)]
    pub dropout_ms: u32,
    #[serde(default)]
    pub longest_dropout_ms: u32,
    /// Signal interruptions = missing + zero + quiet frames.
    #[serde(default)]
    pub interruption_frames: u32,
    #[serde(default)]
    pub interruption_ratio: f32,
    #[serde(default)]
    pub interruption_ms: u32,
    #[serde(default)]
    pub longest_interruption_ms: u32,
    /// CPAL/audio input errors counted during this measurement run.
    #[serde(default)]
    pub audio_errors: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SpeechSummary {
    pub duration_ms: u32,
    pub noise_floor_dbfs: f32,
    pub speech_level_dbfs: f32,
    pub snr_db: f32,
    pub speech_ratio: f32,
    pub peak_dbfs: f32,
    pub clipping_ratio: f32,
    pub active_ms: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TempoSummary {
    pub duration_ms: u32,
    pub noise_floor_dbfs: f32,
    pub speech_level_dbfs: f32,
    pub speech_ratio: f32,
    pub syllables: u32,
    pub syllables_per_second: f32,
    pub pause_count: u32,
    pub pause_p50_ms: u32,
    pub pause_p90_ms: u32,
    pub peak_dbfs: f32,
    pub clipping_ratio: f32,
}

pub struct Meter {
    frame_ms: u32,
    frame_db: Vec<f32>,
    /// Pre-AEC level of the same frame (synchronised pair).
    raw_frame_db: Vec<f32>,
    /// True when all samples of the received clean frame are exactly 0.0.
    frame_zero: Vec<bool>,
    frame_voiced: Vec<bool>,
    sub_db: Vec<f32>,
    peak: f32,
    clipping_samples: u64,
    total_samples: u64,
    threshold_hint_db: f32,
    noise_ref_override: Option<f32>,
}

impl Meter {
    pub fn new(frame_ms: u32, threshold_hint_db: f32) -> Self {
        Self {
            frame_ms: frame_ms.max(10),
            frame_db: Vec::new(),
            raw_frame_db: Vec::new(),
            frame_zero: Vec::new(),
            frame_voiced: Vec::new(),
            sub_db: Vec::new(),
            peak: 0.0,
            clipping_samples: 0,
            total_samples: 0,
            threshold_hint_db,
            noise_ref_override: None,
        }
    }

    pub fn set_threshold_hint(&mut self, threshold_hint_db: f32) {
        self.threshold_hint_db = threshold_hint_db;
    }

    pub fn set_noise_reference(&mut self, noise_ref_dbfs: f32) {
        self.noise_ref_override = Some(noise_ref_dbfs);
    }

    pub fn duration_ms(&self) -> u32 {
        self.frame_db.len() as u32 * self.frame_ms
    }

    pub fn frames(&self) -> u32 {
        self.frame_db.len() as u32
    }

    pub fn frame_ms(&self) -> u32 {
        self.frame_ms
    }

    pub fn peak_dbfs(&self) -> f32 {
        if self.peak > 0.0 {
            (20.0 * self.peak.log10()).max(DIAG_FLOOR_DBFS)
        } else {
            DIAG_FLOOR_DBFS
        }
    }

    pub fn clipping_ratio(&self) -> f32 {
        if self.total_samples == 0 {
            0.0
        } else {
            self.clipping_samples as f32 / self.total_samples as f32
        }
    }

    /// Push one microphone frame (30 ms typical). Only aggregates are kept.
    pub fn push(&mut self, frame: &[f32]) {
        self.push_internal(frame, None);
    }

    /// Push one synchronised pair: AEC-cleaned frame and the raw microphone
    /// frame of the same capture block. Only the two level values are kept.
    pub fn push_with_raw(&mut self, frame: &[f32], raw_frame: &[f32]) {
        let raw_db = if raw_frame.is_empty() {
            None
        } else {
            Some(frame_rms_dbfs(raw_frame))
        };
        self.push_internal(frame, raw_db);
    }

    fn push_internal(&mut self, frame: &[f32], raw_db: Option<f32>) {
        if frame.is_empty() {
            return;
        }
        let db = frame_rms_dbfs(frame);
        let is_zero = frame.iter().all(|s| *s == 0.0);
        let voiced = crate::vad::speech_likeness(frame, self.frame_ms);
        for s in frame {
            let a = s.abs();
            if a > self.peak {
                self.peak = a;
            }
            if a >= 0.999 {
                self.clipping_samples += 1;
            }
        }
        self.total_samples += frame.len() as u64;

        // 10 ms sub-frames for syllable nuclei detection.
        let n_sub = ((frame.len() as f32 / 160.0).round() as usize).max(1);
        let chunk = (frame.len() + n_sub - 1) / n_sub;
        for part in frame.chunks(chunk.max(1)) {
            self.sub_db.push(frame_rms_dbfs(part));
        }

        self.frame_db.push(db);
        self.raw_frame_db.push(raw_db.unwrap_or(db));
        self.frame_zero.push(is_zero);
        self.frame_voiced.push(voiced);
    }

    /// Active reference: frames that are neither digital zeros nor below
    /// SILENCE_MAX_DBFS (-120 dBFS). Returns (active_levels, median, valid).
    fn active_reference(&self) -> (Vec<f32>, f32, bool) {
        let active: Vec<f32> = self
            .frame_db
            .iter()
            .enumerate()
            .filter(|(i, db)| !self.frame_zero.get(*i).copied().unwrap_or(false) && **db >= SILENCE_MAX_DBFS)
            .map(|(_, db)| *db)
            .collect();
        let received = self.frame_db.len();
        let valid = active.len() >= NOISE_ACTIVE_MIN_FRAMES
            && received > 0
            && (active.len() as f32 / received as f32) >= NOISE_ACTIVE_MIN_RATIO;
        let median = if active.is_empty() { DIAG_FLOOR_DBFS } else { median_f32(&active) };
        (active, median, valid)
    }

    pub fn live(&self) -> LiveReading {
        let elapsed_ms = self.duration_ms();
        let frame_db = self.frame_db.last().copied().unwrap_or(DIAG_FLOOR_DBFS);
        let voiced = self.frame_voiced.last().copied().unwrap_or(false);
        let noise_ref = self.noise_ref_override.unwrap_or(-60.0);
        let (_, active_median, active_valid) = self.active_reference();
        // Consistent with the final evaluation: during the noise step the
        // speech threshold is derived from the robust active median + 10 dB
        // (same VAD decision `voiced`); during later steps from the noise ref.
        let speech_threshold: Option<f32> = if self.noise_ref_override.is_some() {
            Some(self.noise_ref_override.unwrap_or(noise_ref) + SPEECH_OFFSET_DB)
        } else if active_valid {
            Some(active_median + SPEECH_OFFSET_DB)
        } else {
            None
        };
        let threshold = speech_threshold.unwrap_or(self.threshold_hint_db);
        let last_zero = self.frame_zero.last().copied().unwrap_or(false);
        let speech_active = speech_threshold
            .map(|t| !last_zero && frame_db >= SILENCE_MAX_DBFS && frame_db > t && voiced)
            .unwrap_or(false);
        let speech_count = if self.frame_db.is_empty() {
            0usize
        } else if self.noise_ref_override.is_some() {
            let mask = self.active_mask_threshold(threshold);
            mask.iter().filter(|v| **v).count()
        } else if active_valid {
            self.frame_db
                .iter()
                .enumerate()
                .zip(self.frame_voiced.iter())
                .filter(|((i, db), v)| {
                    !self.frame_zero.get(*i).copied().unwrap_or(false)
                        && **db >= SILENCE_MAX_DBFS
                        && **db > active_median + SPEECH_OFFSET_DB
                        && **v
                })
                .count()
        } else {
            0
        };
        let speech_ratio = if self.frame_db.is_empty() {
            0.0
        } else {
            speech_count as f32 / self.frame_db.len() as f32
        };
        let raw_last = self.raw_frame_db.last().copied().unwrap_or(frame_db);
        let dropouts = self
            .frame_db
            .iter()
            .enumerate()
            .filter(|(i, db)| {
                let zero = self.frame_zero.get(*i).copied().unwrap_or(false);
                zero || **db < SILENCE_MAX_DBFS
                    || (active_valid && **db < active_median - NOISE_DROPOUT_REL_DB)
            })
            .count() as u32;
        LiveReading {
            frame_db: round1(frame_db),
            peak_dbfs: round1(self.peak_dbfs()),
            noise_ref_dbfs: round1(noise_ref),
            threshold_db: round1(threshold),
            voiced,
            speech_active,
            elapsed_ms,
            speech_ratio: (speech_ratio * 1000.0).round() / 1000.0,
            clipping: self.clipping_ratio() > 0.0 || self.peak >= 0.999,
            pre_aec_dbfs: if self.raw_frame_db.is_empty() { None } else { Some(round1(raw_last)) },
            post_aec_dbfs: if self.frame_db.is_empty() { None } else { Some(round1(frame_db)) },
            pre_post_delta_db: if self.frame_db.is_empty() { None } else { Some(round1(frame_db - raw_last)) },
            dropouts,
        }
    }

    fn active_mask_threshold(&self, threshold_db: f32) -> Vec<bool> {
        self.frame_db
            .iter()
            .zip(self.frame_voiced.iter())
            .map(|(db, voiced)| *db > threshold_db && *voiced)
            .collect()
    }

    pub fn noise_summary(&self) -> NoiseSummary {
        let target = self.duration_ms();
        self.noise_summary_for_target(target)
    }

    /// Noise summary for a planned measurement window `target_ms`. Frames that
    /// did not arrive are reported as missing frames (aggregate only).
    pub fn noise_summary_for_target(&self, target_ms: u32) -> NoiseSummary {
        // All received frames: true percentiles down to DIAG_FLOOR_DBFS (-140).
        let all_median = median_f32(&self.frame_db);
        let mut sorted = self.frame_db.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let p10 = percentile_f32(&sorted, 0.10);
        let p90 = percentile_f32(&sorted, 0.90);
        // Robust active reference (frames >= -120 dBFS, non-zero).
        let (active_levels, active_median, active_valid) = self.active_reference();
        let mut active_sorted = active_levels.clone();
        active_sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let active_p10 = if active_sorted.is_empty() { DIAG_FLOOR_DBFS } else { percentile_f32(&active_sorted, 0.10) };
        let active_p90 = if active_sorted.is_empty() { DIAG_FLOOR_DBFS } else { percentile_f32(&active_sorted, 0.90) };
        let noise_floor = active_median;
        // Stability is computed on the active frames only, so the numeric floor
        // of silent frames cannot inflate it.
        let stability = (active_p90 - active_p10).max(0.0);
        // Diagnostic: legacy max-min range of 270 ms block means.
        let window = ((250 + self.frame_ms - 1) / self.frame_ms).max(1) as usize;
        let mut means = Vec::new();
        for chunk in self.frame_db.chunks(window) {
            if chunk.len() * 2 < window && !means.is_empty() {
                continue;
            }
            let mean = chunk.iter().sum::<f32>() / chunk.len() as f32;
            means.push(mean);
        }
        let block_range = if means.len() >= 2 {
            let hi = means.iter().cloned().fold(f32::MIN, f32::max);
            let lo = means.iter().cloned().fold(f32::MAX, f32::min);
            (hi - lo).max(0.0)
        } else {
            0.0
        };
        // Outliers are counted on active frames relative to the robust active
        // median, so the numeric floor cannot create artificial outliers.
        let outlier_frames = self
            .frame_db
            .iter()
            .enumerate()
            .filter(|(i, db)| {
                let zero = self.frame_zero.get(*i).copied().unwrap_or(false);
                !zero && **db >= SILENCE_MAX_DBFS && **db > noise_floor + NOISE_OUTLIER_EXCESS_DB
            })
            .count() as u32;
        let outlier_ratio = if self.frame_db.is_empty() {
            0.0
        } else {
            ((outlier_frames as f32 / self.frame_db.len() as f32) * 1000.0).round() / 1000.0
        };
        let max_active = active_levels.iter().cloned().fold(f32::MIN, f32::max);
        let outlier_excess_db = if active_levels.is_empty() {
            0.0
        } else {
            (max_active - noise_floor).max(0.0)
        };
        // Speech-like frames during the quiet step: same rule live() uses.
        let speech_threshold = noise_floor + SPEECH_OFFSET_DB;
        let speech_frames = if active_valid {
            self.frame_db
                .iter()
                .enumerate()
                .zip(self.frame_voiced.iter())
                .filter(|((i, db), voiced)| {
                    let zero = self.frame_zero.get(*i).copied().unwrap_or(false);
                    !zero && **db >= SILENCE_MAX_DBFS && **db > speech_threshold && **voiced
                })
                .count()
        } else {
            0
        };
        let speech_ratio = if self.frame_db.is_empty() {
            0.0
        } else {
            ((speech_frames as f32 / self.frame_db.len() as f32) * 1000.0).round() / 1000.0
        };
        // ---- Signal integrity: interruptions, dropouts and pre/post AEC ----
        let received_frames = self.frame_db.len() as u32;
        let expected_frames = if target_ms == 0 {
            received_frames
        } else {
            ((target_ms + self.frame_ms - 1) / self.frame_ms).max(1)
        };
        let missing_frames = expected_frames.saturating_sub(received_frames);
        let missing_ms = missing_frames * self.frame_ms;
        let zero_frames = self.frame_zero.iter().filter(|z| **z).count() as u32;
        // Absolute silence: true digital zeros + non-zero near-silent frames.
        let near_silent_mask: Vec<bool> = self
            .frame_db
            .iter()
            .enumerate()
            .map(|(i, db)| !self.frame_zero.get(i).copied().unwrap_or(false) && *db < SILENCE_MAX_DBFS)
            .collect();
        let near_silent_frames = near_silent_mask.iter().filter(|v| **v).count() as u32;
        let silent_mask: Vec<bool> = self
            .frame_zero
            .iter()
            .enumerate()
            .map(|(i, zero)| *zero || near_silent_mask.get(i).copied().unwrap_or(false))
            .collect();
        let silent_frames = silent_mask.iter().filter(|v| **v).count() as u32;
        let active_frames = received_frames.saturating_sub(silent_frames);
        let frames_at_floor = self.frame_db.iter().filter(|db| **db <= DIAG_FLOOR_DBFS).count() as u32;
        // Relative level dropouts only with a meaningful active reference.
        let quiet_threshold = noise_floor - NOISE_DROPOUT_REL_DB;
        let quiet_mask: Vec<bool> = self
            .frame_db
            .iter()
            .enumerate()
            .map(|(i, db)| {
                active_valid
                    && !silent_mask.get(i).copied().unwrap_or(false)
                    && *db < quiet_threshold
            })
            .collect();
        let quiet_frames = quiet_mask.iter().filter(|v| **v).count() as u32;
        // V06C practical: relative level dips (quiet_mask) are statistical
        // level anomalies, NOT technical interruptions. Only missing frames,
        // exact digital zeros and near-silent frames count as technical
        // dropouts/interruptions.
        let dropout_frames = silent_frames;
        let longest_run_mask = |mask: &[bool]| -> u32 {
            let mut longest = 0u32;
            let mut current = 0u32;
            for flag in mask {
                if *flag {
                    current += 1;
                    longest = longest.max(current);
                } else {
                    current = 0;
                }
            }
            longest
        };
        let longest_silent_ms = longest_run_mask(&silent_mask) * self.frame_ms;
        let longest_dropout_ms = longest_silent_ms;
        let dropout_ms = dropout_frames * self.frame_ms;
        let interruption_frames = missing_frames + dropout_frames;
        let interruption_ms = missing_ms + dropout_ms;
        let longest_interruption_ms = longest_dropout_ms.max(if missing_frames > 0 { missing_ms } else { 0 });
        let ratio = |count: u32| -> f32 {
            ((count as f32 / expected_frames.max(1) as f32) * 1000.0).round() / 1000.0
        };
        // Pre-AEC vs post-AEC, synchronised per received frame.
        let pre_aec_p50 = median_f32(&self.raw_frame_db);
        let mut delta_sum = 0.0f64;
        let mut delta_min = f32::MAX;
        let mut delta_max = f32::MIN;
        let pair_count = self.frame_db.len().min(self.raw_frame_db.len());
        for i in 0..pair_count {
            let delta = self.frame_db[i] - self.raw_frame_db[i];
            delta_sum += delta as f64;
            delta_min = delta_min.min(delta);
            delta_max = delta_max.max(delta);
        }
        let (delta_mean, delta_min, delta_max) = if pair_count > 0 {
            ((delta_sum / pair_count as f64) as f32, delta_min, delta_max)
        } else {
            (0.0, 0.0, 0.0)
        };
        NoiseSummary {
            duration_ms: self.duration_ms(),
            run_id: String::new(),
            noise_floor_dbfs: if active_levels.is_empty() { round1(all_median) } else { round1(noise_floor) },
            stability_db: round1(stability),
            block_range_db: round1(block_range),
            outlier_frames,
            outlier_ratio,
            outlier_excess_db: round1(outlier_excess_db),
            speech_ratio,
            peak_dbfs: round1(self.peak_dbfs()),
            clipping_ratio: (self.clipping_ratio() * 100_000.0).round() / 100_000.0,
            p10_dbfs: round1(p10),
            p50_dbfs: round1(all_median),
            p90_dbfs: round1(p90),
            frames_at_floor,
            active_frames,
            active_ratio: ratio(active_frames),
            active_median_dbfs: round1(active_median),
            active_reference_valid: active_valid,
            active_p10_dbfs: round1(active_p10),
            active_p90_dbfs: round1(active_p90),
            silent_frames,
            silent_ratio: ratio(silent_frames),
            silent_ms: silent_frames * self.frame_ms,
            longest_silent_ms,
            near_silent_frames,
            near_silent_ratio: ratio(near_silent_frames),
            near_silent_ms: near_silent_frames * self.frame_ms,
            pre_aec_p50_dbfs: round1(pre_aec_p50),
            post_aec_p50_dbfs: round1(all_median),
            pre_post_delta_mean_db: round1(delta_mean),
            pre_post_delta_min_db: round1(delta_min),
            pre_post_delta_max_db: round1(delta_max),
            expected_frames,
            received_frames,
            missing_frames,
            missing_ms,
            zero_frames,
            zero_ratio: ratio(zero_frames),
            zero_ms: zero_frames * self.frame_ms,
            quiet_frames,
            quiet_ratio: ratio(quiet_frames),
            quiet_ms: quiet_frames * self.frame_ms,
            dropout_frames,
            dropout_ratio: ratio(dropout_frames),
            dropout_ms,
            longest_dropout_ms,
            interruption_frames,
            interruption_ratio: ratio(interruption_frames),
            interruption_ms,
            longest_interruption_ms,
            audio_errors: 0,
        }
    }

    pub fn speech_summary(&self, noise_floor_dbfs: f32) -> SpeechSummary {
        let threshold = noise_floor_dbfs + SPEECH_OFFSET_DB;
        let mask = self.active_mask_threshold(threshold);
        let active: Vec<f32> = self
            .frame_db
            .iter()
            .zip(mask.iter())
            .filter(|(_, active)| **active)
            .map(|(db, _)| *db)
            .collect();
        let speech_level = if active.is_empty() {
            noise_floor_dbfs
        } else {
            active.iter().sum::<f32>() / active.len() as f32
        };
        let duration_ms = self.duration_ms();
        let active_ms = active.len() as u32 * self.frame_ms;
        SpeechSummary {
            duration_ms,
            noise_floor_dbfs: round1(noise_floor_dbfs),
            speech_level_dbfs: round1(speech_level),
            snr_db: round1((speech_level - noise_floor_dbfs).max(0.0)),
            speech_ratio: if self.frame_db.is_empty() {
                0.0
            } else {
                ((active.len() as f32 / self.frame_db.len() as f32) * 1000.0).round() / 1000.0
            },
            peak_dbfs: round1(self.peak_dbfs()),
            clipping_ratio: (self.clipping_ratio() * 100_000.0).round() / 100_000.0,
            active_ms,
        }
    }

    fn count_syllables(&self, threshold_db: f32) -> u32 {
        if self.sub_db.len() < 5 {
            return 0;
        }
        // Smooth with a 3-point moving average.
        let mut smooth = Vec::with_capacity(self.sub_db.len());
        for i in 0..self.sub_db.len() {
            let lo = i.saturating_sub(1);
            let hi = (i + 2).min(self.sub_db.len());
            let mean = self.sub_db[lo..hi].iter().sum::<f32>() / (hi - lo) as f32;
            smooth.push(mean);
        }
        let sub_ms = 10u32;
        let radius = 4usize;
        let prom_radius = 8usize;
        let min_dist = (SYLLABLE_MIN_SPACING_MS / sub_ms).max(1) as usize;
        let mut candidates: Vec<(usize, f32)> = Vec::new();
        for i in 0..smooth.len() {
            let v = smooth[i];
            if v <= threshold_db || v <= -85.0 {
                continue;
            }
            let lo = i.saturating_sub(radius);
            let hi = (i + radius + 1).min(smooth.len());
            let is_peak = smooth[lo..hi].iter().all(|o| *o <= v + 1e-6)
                && (i == lo || smooth[lo..i].iter().all(|o| *o < v - 1e-6) || smooth[i + 1..hi].iter().all(|o| *o <= v + 1e-6));
            if !is_peak {
                continue;
            }
            let plo = i.saturating_sub(prom_radius);
            let phi = (i + prom_radius + 1).min(smooth.len());
            let local_min = smooth[plo..phi].iter().cloned().fold(f32::MAX, f32::min);
            if v - local_min < SYLLABLE_MIN_PROMINENCE_DB {
                continue;
            }
            candidates.push((i, v));
        }
        // Non-maximum suppression: highest peaks first, at least `min_dist` apart.
        candidates.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal).then(a.0.cmp(&b.0)));
        let mut kept: Vec<usize> = Vec::new();
        for (idx, _) in candidates {
            if kept.iter().all(|k| k.abs_diff(idx) >= min_dist) {
                kept.push(idx);
            }
        }
        kept.len() as u32
    }

    fn speech_segments(&self, threshold_db: f32) -> (Vec<(u32, u32)>, u32) {
        let active = self.active_mask_threshold(threshold_db);
        let merge_gap_frames = ((120 + self.frame_ms - 1) / self.frame_ms).max(1);
        let mut segments: Vec<(u32, u32)> = Vec::new();
        let mut start: Option<u32> = None;
        let mut last_active: u32 = 0;
        for (i, is_active) in active.iter().enumerate() {
            let i = i as u32;
            if *is_active {
                match start {
                    None => {
                        start = Some(i);
                        last_active = i;
                    }
                    Some(_) => last_active = i,
                }
            } else if let Some(s) = start {
                if i - last_active > merge_gap_frames {
                    segments.push((s, last_active));
                    start = None;
                }
            }
        }
        if let Some(s) = start {
            segments.push((s, last_active));
        }
        let active_frames = active.iter().filter(|v| **v).count() as u32;
        (segments, active_frames)
    }

    pub fn tempo_summary(&self, noise_floor_dbfs: f32) -> TempoSummary {
        let threshold = noise_floor_dbfs + SPEECH_OFFSET_DB;
        let mask = self.active_mask_threshold(threshold);
        let active: Vec<f32> = self
            .frame_db
            .iter()
            .zip(mask.iter())
            .filter(|(_, active)| **active)
            .map(|(db, _)| *db)
            .collect();
        let speech_level = if active.is_empty() {
            noise_floor_dbfs
        } else {
            active.iter().sum::<f32>() / active.len() as f32
        };
        let (segments, active_frames) = self.speech_segments(threshold);
        let mut pauses_ms: Vec<u32> = Vec::new();
        for pair in segments.windows(2) {
            let gap_frames = pair[1].0.saturating_sub(pair[0].1 + 1);
            let gap_ms = gap_frames * self.frame_ms;
            if gap_ms >= MIN_PAUSE_MS {
                pauses_ms.push(gap_ms.min(MAX_PAUSE_MS));
            }
        }
        pauses_ms.sort_unstable();
        // Speaking time = merged speech segments (short gaps inside a phrase
        // count as speaking, long pauses do not).
        let span_ms: u32 = segments
            .iter()
            .map(|(s, e)| (e.saturating_sub(*s) + 1) * self.frame_ms)
            .sum();
        let syllables = self.count_syllables(threshold);
        let rate = if span_ms >= 200 {
            syllables as f32 / (span_ms as f32 / 1000.0)
        } else {
            0.0
        };
        let _ = active_frames;
        TempoSummary {
            duration_ms: self.duration_ms(),
            noise_floor_dbfs: round1(noise_floor_dbfs),
            speech_level_dbfs: round1(speech_level),
            speech_ratio: if self.frame_db.is_empty() {
                0.0
            } else {
                ((active_frames as f32 / self.frame_db.len() as f32) * 1000.0).round() / 1000.0
            },
            syllables,
            syllables_per_second: round1(rate),
            pause_count: pauses_ms.len() as u32,
            pause_p50_ms: percentile(&pauses_ms, 0.5),
            pause_p90_ms: percentile(&pauses_ms, 0.9),
            peak_dbfs: round1(self.peak_dbfs()),
            clipping_ratio: (self.clipping_ratio() * 100_000.0).round() / 100_000.0,
        }
    }
}

/// Pairwise difference map for echo tests `<id> -> (duration_ms, suppression_db)`.
pub type EchoFiles = BTreeMap<String, (u32, f32)>;

#[cfg(test)]
pub mod testgen {
    use super::*;

    pub fn sample_rate() -> u32 {
        16_000
    }

    /// Deterministic pseudo-noise frame (white noise, rejected by the spectral gate).
    pub fn noise_frame(seed: &mut u64, amp: f32, len: usize) -> Vec<f32> {
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let r = ((*seed >> 33) as f32 / (1u64 << 31) as f32) - 1.0;
            out.push(r * amp);
        }
        out
    }

    pub fn tone_frame(freq: f32, amp: f32, len: usize, phase: &mut f32) -> Vec<f32> {
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            *phase += 2.0 * std::f32::consts::PI * freq / sample_rate() as f32;
            if *phase > 2.0 * std::f32::consts::PI {
                *phase -= 2.0 * std::f32::consts::PI;
            }
            out.push(phase.sin() * amp);
        }
        out
    }

    /// Speech-like syllable train: `syllables` bursts of 90 ms tone with 70 ms
    /// gaps, followed by `pause_ms` silence. Deterministic.
    pub fn syllables(freq: f32, amp: f32, syllables: usize, pause_ms: u32) -> Vec<f32> {
        let sr = sample_rate() as usize;
        let mut out = Vec::new();
        let mut phase = 0.0f32;
        for _ in 0..syllables {
            let burst = sr * 110 / 1000;
            let mut b = tone_frame(freq, amp, burst, &mut phase);
            // 10 ms fade in/out so the envelope has syllable-like ramps.
            let fade = sr / 100;
            for i in 0..fade.min(b.len()) {
                let g = i as f32 / fade as f32;
                b[i] *= g;
                let last = b.len() - 1 - i;
                b[last] *= g;
            }
            out.extend(b);
            out.extend(std::iter::repeat(0.0).take(sr * 70 / 1000));
        }
        out.extend(std::iter::repeat(0.0).take(sr * pause_ms as usize / 1000));
        out
    }

    pub fn pushes(meter: &mut Meter, samples: &[f32], frame_ms: u32) {
        let frame_len = sample_rate() as usize * frame_ms as usize / 1000;
        for chunk in samples.chunks_exact(frame_len) {
            meter.push(chunk);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testgen::*;
    use super::*;

    #[test]
    fn noise_floor_is_median_and_stable_for_steady_room_noise() {
        let mut meter = Meter::new(30, -45.0);
        let mut seed = 7u64;
        let amp = 0.001; // ~ -63 dBFS RMS for uniform noise
        for _ in 0..100 {
            meter.push(&noise_frame(&mut seed, amp, 480));
        }
        let sum = meter.noise_summary();
        assert_eq!(sum.duration_ms, 3000);
        assert!((sum.noise_floor_dbfs - (-63.0)).abs() < 2.0, "{sum:?}");
        assert!(sum.stability_db < 1.0, "{sum:?}");
        assert_eq!(sum.clipping_ratio, 0.0);
        assert!(meter.live().noise_ref_dbfs == -60.0);
    }

    #[test]
    fn noise_stability_detects_sustained_burst() {
        let mut meter = Meter::new(30, -45.0);
        let mut seed = 11u64;
        for _ in 0..100 {
            meter.push(&noise_frame(&mut seed, 0.001, 480));
        }
        let quiet = meter.noise_summary();
        let mut loud = Meter::new(30, -45.0);
        let mut seed = 11u64;
        // 15 of 100 frames loud: p90 is loud, p10 is quiet -> robust metric high.
        for i in 0..100 {
            let amp = if (40..55).contains(&i) { 0.05 } else { 0.001 };
            loud.push(&noise_frame(&mut seed, amp, 480));
        }
        let moving = loud.noise_summary();
        assert!(moving.stability_db > quiet.stability_db + 20.0, "{moving:?}");
        assert!(moving.outlier_frames >= 10, "{moving:?}");
    }

    #[test]
    fn impulse_outlier_is_counted_but_does_not_dominate_robust_stability() {
        let mut meter = Meter::new(30, -45.0);
        let mut seed = 13u64;
        for i in 0..100 {
            // One single loud click frame (-94 dB above room noise).
            let amp = if i == 50 { 0.5 } else { 0.001 };
            meter.push(&noise_frame(&mut seed, amp, 480));
        }
        let sum = meter.noise_summary();
        // p90 - p10 stays near the steady room noise (well below 6 dB) ...
        assert!(sum.stability_db < 3.0, "robust metric must ignore one click: {sum:?}");
        // ... while the block range and the outlier counter still show it.
        assert!(sum.block_range_db > 3.0, "{sum:?}");
        assert_eq!(sum.outlier_frames, 1, "{sum:?}");
        assert!(sum.outlier_excess_db > 30.0, "{sum:?}");
        assert!((sum.outlier_ratio - 0.01).abs() < 0.002, "{sum:?}");
        assert_eq!(sum.speech_ratio, 0.0, "white noise is not speech: {sum:?}");
    }

    #[test]
    fn fluctuating_room_noise_gives_moderate_robust_range() {
        let mut meter = Meter::new(30, -45.0);
        let mut seed = 17u64;
        for i in 0..100 {
            // Slow room-noise swing: three levels of ~4 dB over the window.
            let amp = if i < 34 { 0.001 } else if i < 67 { 0.0016 } else { 0.0013 };
            meter.push(&noise_frame(&mut seed, amp, 480));
        }
        let sum = meter.noise_summary();
        assert!(sum.stability_db > 3.0 && sum.stability_db < 7.0, "{sum:?}");
        assert_eq!(sum.outlier_frames, 0, "{sum:?}");
    }

    #[test]
    fn speech_summary_measures_snr_and_ratio() {
        let mut meter = Meter::new(30, -45.0);
        let mut seed = 3u64;
        for _ in 0..100 {
            meter.push(&noise_frame(&mut seed, 0.001, 480));
        }
        let noise = meter.noise_summary();
        let mut speech = Meter::new(30, -45.0);
        let mut phase = 0.0;
        for i in 0..160 {
            if (35..115).contains(&i) {
                speech.push(&tone_frame(220.0, 0.12, 480, &mut phase));
            } else {
                speech.push(&noise_frame(&mut seed, 0.001, 480));
            }
        }
        let s = speech.speech_summary(noise.noise_floor_dbfs);
        assert!(s.snr_db > 25.0, "{s:?}");
        assert!((s.speech_ratio - 0.5).abs() < 0.05, "{s:?}");
        assert!(s.speech_level_dbfs > noise.noise_floor_dbfs + 25.0);
        assert_eq!(s.clipping_ratio, 0.0);
    }

    #[test]
    fn clipping_is_detected() {
        let mut meter = Meter::new(30, -45.0);
        let mut phase = 0.0;
        for _ in 0..10 {
            meter.push(&tone_frame(200.0, 1.0, 480, &mut phase));
        }
        let s = meter.noise_summary();
        assert!(s.clipping_ratio > 0.0, "{s:?}");
        assert!(s.peak_dbfs >= -0.1, "{s:?}");
    }

    #[test]
    fn continuous_fan_noise_is_stable_without_interruptions() {
        let mut meter = Meter::new(30, -45.0);
        let mut seed = 41u64;
        for i in 0..100 {
            // Continuous broadband fan-like noise with small natural jitter.
            let amp = 0.001 * (1.0 + 0.05 * ((i % 7) as f32 - 3.0) / 3.0);
            meter.push(&noise_frame(&mut seed, amp, 480));
        }
        let s = meter.noise_summary_for_target(3000);
        assert!(s.stability_db < 3.0, "{s:?}");
        assert!(s.p10_dbfs <= s.p50_dbfs && s.p50_dbfs <= s.p90_dbfs, "{s:?}");
        assert_eq!(s.expected_frames, 100);
        assert_eq!(s.received_frames, 100);
        assert_eq!(s.missing_frames, 0);
        assert_eq!(s.zero_frames, 0);
        assert_eq!(s.quiet_frames, 0);
        assert_eq!(s.dropout_frames, 0);
        assert_eq!(s.interruption_frames, 0);
        assert_eq!(s.interruption_ratio, 0.0);
        assert_eq!(s.longest_interruption_ms, 0);
    }

    #[test]
    fn relative_level_dips_are_statistical_not_technical_interruptions() {
        let mut meter = Meter::new(30, -45.0);
        let mut seed = 43u64;
        for i in 0..100 {
            // 4 frames (120 ms) non-zero but ~26 dB quieter than the room level.
            let amp = if (20..24).contains(&i) { 0.00005 } else { 0.001 };
            meter.push(&noise_frame(&mut seed, amp, 480));
        }
        let s = meter.noise_summary_for_target(3000);
        assert_eq!(s.quiet_frames, 4, "{s:?}");
        assert_eq!(s.zero_frames, 0, "{s:?}");
        assert_eq!(s.near_silent_frames, 0, "{s:?}");
        assert_eq!(s.missing_frames, 0, "{s:?}");
        assert_eq!(s.dropout_frames, 0, "relative dips are not dropouts: {s:?}");
        assert_eq!(s.interruption_frames, 0, "relative dips are not technical interruptions: {s:?}");
        assert_eq!(s.longest_dropout_ms, 0);
        assert_eq!(s.longest_interruption_ms, 0);
        assert_eq!(s.interruption_ratio, 0.0);
        assert!((s.quiet_ratio - 0.04).abs() < 0.001, "{s:?}");
        let ev = crate::calibration::gates::evaluate_noise(&s);
        assert!(!ev.passed, "target not met, but warning path");
        assert!(ev.feedback.iter().any(|f| f.gate == "noise_relative_dips_max" && !f.passed));
        assert!(ev.feedback.iter().any(|f| f.gate == "noise_interruptions_max" && f.passed));
        assert_eq!(crate::calibration::gates::classify_noise(&s), crate::calibration::gates::NoiseClass::Limited);
        assert!(crate::calibration::gates::evaluate_noise_accepted(&s).passed);
    }

    #[test]
    fn artificial_zeros_quiet_frames_and_missing_frames_stay_separate() {
        let mut meter = Meter::new(30, -45.0);
        let mut seed = 47u64;
        // 98 received frames for a 100-frame (3 s) target: 2 frames are missing.
        for i in 0..98 {
            if (10..12).contains(&i) {
                meter.push(&vec![0.0f32; 480]);
            } else {
                meter.push(&noise_frame(&mut seed, 0.001, 480));
            }
        }
        let s = meter.noise_summary_for_target(3000);
        assert_eq!(s.expected_frames, 100, "{s:?}");
        assert_eq!(s.received_frames, 98, "{s:?}");
        assert_eq!(s.missing_frames, 2, "{s:?}");
        assert_eq!(s.missing_ms, 60, "{s:?}");
        assert_eq!(s.zero_frames, 2, "{s:?}");
        assert_eq!(s.zero_ms, 60, "{s:?}");
        assert_eq!(s.quiet_frames, 0, "{s:?}");
        assert_eq!(s.dropout_frames, 2, "{s:?}");
        assert_eq!(s.longest_dropout_ms, 60, "{s:?}");
        assert_eq!(s.interruption_frames, 4, "{s:?}");
        assert_eq!(s.interruption_ms, 120, "{s:?}");
        assert_eq!(s.longest_interruption_ms, 60, "{s:?}");
        assert!((s.interruption_ratio - 0.04).abs() < 0.001, "{s:?}");
    }

    #[test]
    fn ten_relative_dips_are_limited_with_warning_not_technical_unsuitable() {
        let mut meter = Meter::new(30, -45.0);
        let mut seed = 53u64;
        // 10 frames 27 dB below the room level, but all frames delivered and >-120 dBFS.
        for i in 0..100 {
            let amp = if i < 10 { 0.00004 } else { 0.001 };
            meter.push(&noise_frame(&mut seed, amp, 480));
        }
        let s = meter.noise_summary_for_target(3000);
        assert!(s.stability_db > 20.0, "observed 27.5 dB class: {s:?}");
        assert!((s.p10_dbfs - s.p50_dbfs).abs() > 15.0, "{s:?}");
        assert_eq!(s.quiet_frames, 10, "{s:?}");
        assert_eq!(s.zero_frames, 0, "{s:?}");
        assert_eq!(s.missing_frames, 0, "{s:?}");
        assert_eq!(s.dropout_frames, 0, "{s:?}");
        assert_eq!(s.interruption_frames, 0, "{s:?}");
        assert_eq!(s.longest_dropout_ms, 0, "{s:?}");
        assert_eq!(s.longest_interruption_ms, 0, "{s:?}");
        assert_eq!(s.interruption_ratio, 0.0, "{s:?}");
        assert_eq!(crate::calibration::gates::classify_noise(&s), crate::calibration::gates::NoiseClass::Limited);
        let ev = crate::calibration::gates::evaluate_noise(&s);
        assert!(!ev.passed);
        assert!(ev.feedback.iter().any(|f| f.gate == "noise_relative_dips_max" && !f.passed));
        assert!(ev.feedback.iter().any(|f| f.gate == "noise_interruptions_max" && f.passed));
        assert!(crate::calibration::gates::evaluate_noise_accepted(&s).passed, "technically usable -> warning path");
    }

    #[test]
    fn level_fluctuations_do_not_trigger_the_interruption_gate() {
        let mut meter = Meter::new(30, -45.0);
        let mut seed = 59u64;
        // Slow 5 dB room-noise swing over the window, no dropouts.
        for i in 0..100 {
            let amp = if i < 50 { 0.001 } else { 0.0018 };
            meter.push(&noise_frame(&mut seed, amp, 480));
        }
        let s = meter.noise_summary_for_target(3000);
        assert!(s.stability_db > 3.0 && s.stability_db < 9.0, "{s:?}");
        assert_eq!(s.quiet_frames, 0, "{s:?}");
        assert_eq!(s.zero_frames, 0, "{s:?}");
        assert_eq!(s.interruption_frames, 0, "{s:?}");
        assert!(s.longest_interruption_ms == 0, "{s:?}");
    }

    #[test]
    fn pre_and_post_aec_levels_are_paired_and_aggregated() {
        let mut meter = Meter::new(30, -45.0);
        let mut seed = 61u64;
        for _ in 0..100 {
            let clean = noise_frame(&mut seed, 0.001, 480);
            let raw = noise_frame(&mut seed, 0.002, 480);
            meter.push_with_raw(&clean, &raw);
        }
        let s = meter.noise_summary_for_target(3000);
        // Clean is ~6 dB below raw; per-frame pairs give a tight delta range.
        assert!(s.pre_aec_p50_dbfs > s.post_aec_p50_dbfs + 4.0, "{s:?}");
        assert!(s.pre_post_delta_mean_db < -4.0 && s.pre_post_delta_mean_db > -8.0, "{s:?}");
        assert!(s.pre_post_delta_max_db - s.pre_post_delta_min_db < 2.0, "{s:?}");
        let live = meter.live();
        assert!(live.pre_aec_dbfs.unwrap() > live.post_aec_dbfs.unwrap());
        assert!(live.pre_post_delta_db.unwrap() < -4.0);
    }

    #[test]
    fn tempo_counts_syllables_rate_and_pauses() {
        let mut meter = Meter::new(30, -45.0);
        let noise_floor = -63.0;
        meter.set_noise_reference(noise_floor);
        // 3 sentences x 6 syllables + 550 ms pause between sentences, plus padding.
        let mut samples = Vec::new();
        samples.extend(std::iter::repeat(0.0).take(16_000 * 400 / 1000));
        for s in 0..3 {
            samples.extend(syllables(220.0 + s as f32 * 30.0, 0.12, 6, if s < 2 { 550 } else { 0 }));
        }
        samples.extend(std::iter::repeat(0.0).take(16_000 * 600 / 1000));
        pushes(&mut meter, &samples, 30);
        let t = meter.tempo_summary(noise_floor);
        assert_eq!(t.syllables, 18, "{t:?}");
        assert_eq!(t.pause_count, 2, "{t:?}");
        assert!((t.pause_p50_ms as i64 - 570).abs() <= 90, "{t:?}");
        assert!((t.syllables_per_second - 5.9).abs() < 0.9, "{t:?}");
        assert!(t.speech_ratio > 0.35, "{t:?}");
    }

    #[test]
    fn true_digital_zeros_are_distinct_from_the_numeric_floor() {
        let mut meter = Meter::new(30, -45.0);
        for _ in 0..100 {
            meter.push(&vec![0.0f32; 480]);
        }
        let s = meter.noise_summary_for_target(3000);
        assert_eq!(s.zero_frames, 100, "{s:?}");
        assert_eq!(s.near_silent_frames, 0, "{s:?}");
        assert_eq!(s.silent_frames, 100, "{s:?}");
        assert_eq!(s.silent_ratio, 1.0, "{s:?}");
        assert_eq!(s.frames_at_floor, 100, "{s:?}");
        assert_eq!(s.p10_dbfs, DIAG_FLOOR_DBFS, "{s:?}");
        assert_eq!(s.p50_dbfs, DIAG_FLOOR_DBFS, "{s:?}");
        assert_eq!(s.p90_dbfs, DIAG_FLOOR_DBFS, "{s:?}");
        assert!(!s.active_reference_valid, "{s:?}");
        assert_eq!(s.active_frames, 0, "{s:?}");
        assert_eq!(s.quiet_frames, 0, "relative dropouts need a valid reference: {s:?}");
        let ev = crate::calibration::gates::evaluate_noise(&s);
        assert!(!ev.passed);
        assert!(ev.gates.iter().any(|g| g.id == "noise_silence_max" && !g.passed));
        assert_eq!(crate::calibration::gates::classify_noise(&s), crate::calibration::gates::NoiseClass::Unsuitable);
        // Half zeros + half steady active noise: zero and active stay separate.
        let mut mixed = Meter::new(30, -45.0);
        let mut seed = 71u64;
        for i in 0..100 {
            if i < 50 {
                mixed.push(&vec![0.0f32; 480]);
            } else {
                mixed.push(&noise_frame(&mut seed, 0.001, 480));
            }
        }
        let m = mixed.noise_summary_for_target(3000);
        assert_eq!(m.zero_frames, 50, "{m:?}");
        assert_eq!(m.near_silent_frames, 0, "{m:?}");
        assert_eq!(m.frames_at_floor, 50, "{m:?}");
        assert_eq!(m.active_frames, 50, "{m:?}");
        assert!(m.active_reference_valid, "{m:?}");
        assert!((m.active_median_dbfs - (-64.8)).abs() < 2.0, "{m:?}");
        assert!((m.p50_dbfs - ((DIAG_FLOOR_DBFS - 64.8) / 2.0)).abs() < 3.0, "{m:?}");
    }

    #[test]
    fn near_silent_frames_below_minus_120_dbfs_are_detected_not_clamped_to_minus_100() {
        let mut meter = Meter::new(30, -45.0);
        let mut seed = 73u64;
        // 83 frames at about -131 dBFS RMS (non-zero, below -120 dBFS).
        for _ in 0..83 {
            meter.push(&noise_frame(&mut seed, 5e-7, 480));
        }
        for _ in 0..17 {
            meter.push(&noise_frame(&mut seed, 0.001, 480));
        }
        let s = meter.noise_summary_for_target(3000);
        assert_eq!(s.zero_frames, 0, "{s:?}");
        assert_eq!(s.near_silent_frames, 83, "{s:?}");
        assert_eq!(s.silent_frames, 83, "{s:?}");
        assert!((s.silent_ratio - 0.83).abs() < 0.001, "{s:?}");
        assert_eq!(s.silent_ms, 2490, "{s:?}");
        assert_eq!(s.longest_silent_ms, 2490, "{s:?}");
        assert_eq!(s.frames_at_floor, 0, "real dB below -120, not the numeric floor: {s:?}");
        assert!(s.p10_dbfs < -125.0 && s.p50_dbfs < -125.0, "no -100 clamp: {s:?}");
        assert!(!s.active_reference_valid, "17 % active frames are not a valid reference: {s:?}");
        assert_eq!(s.active_frames, 17, "{s:?}");
        assert!((s.active_median_dbfs - (-64.8)).abs() < 2.0, "{s:?}");
        assert_eq!(s.quiet_frames, 0, "relative dropouts need a valid reference: {s:?}");
        assert_eq!(s.dropout_frames, 83, "near-silent frames are technical dropouts: {s:?}");
        assert_eq!(s.interruption_frames, 83, "near-silent frames are technical interruptions, relative dips are not: {s:?}");
        assert!((s.interruption_ratio - 0.83).abs() < 0.001, "{s:?}");
        let ev = crate::calibration::gates::evaluate_noise(&s);
        assert!(!ev.passed);
        assert!(ev.gates.iter().any(|g| g.id == "noise_silence_max" && !g.passed));
        let fb = ev.feedback.iter().find(|f| f.gate == "noise_silence_max").unwrap();
        assert!(fb.message.contains("nicht bestätigt"), "{}", fb.message);
    }

    #[test]
    fn dither_like_rest_level_is_separated_from_true_zero() {
        let mut meter = Meter::new(30, -45.0);
        let mut seed = 79u64;
        // 50 exact zero frames and 50 non-zero dither frames around -125 dBFS.
        for i in 0..100 {
            if i < 50 {
                meter.push(&vec![0.0f32; 480]);
            } else {
                meter.push(&noise_frame(&mut seed, 1e-6, 480));
            }
        }
        let s = meter.noise_summary_for_target(3000);
        assert_eq!(s.zero_frames, 50, "{s:?}");
        assert_eq!(s.near_silent_frames, 50, "{s:?}");
        assert_eq!(s.silent_frames, 100, "{s:?}");
        assert_eq!(s.frames_at_floor, 50, "only the exact zeros hit the numeric floor: {s:?}");
        let mut dither_only = Meter::new(30, -45.0);
        let mut seed2 = 83u64;
        for _ in 0..100 {
            dither_only.push(&noise_frame(&mut seed2, 1e-6, 480));
        }
        let d = dither_only.noise_summary_for_target(3000);
        assert_eq!(d.zero_frames, 0, "{d:?}");
        assert_eq!(d.near_silent_frames, 100, "{d:?}");
        assert_eq!(d.frames_at_floor, 0, "{d:?}");
        assert!(d.p50_dbfs < -120.0 && d.p50_dbfs > DIAG_FLOOR_DBFS, "{d:?}");
        assert!(!d.active_reference_valid, "{d:?}");
    }

    #[test]
    fn simulated_noise_gate_dropouts_are_relative_dropouts_and_interruptions() {
        let mut meter = Meter::new(30, -45.0);
        let mut seed = 89u64;
        for i in 0..100 {
            // Gate closes for 10 frames (300 ms): ~27 dB quieter, still >= -120 dBFS.
            let amp = if (30..40).contains(&i) { 0.00004 } else { 0.001 };
            meter.push(&noise_frame(&mut seed, amp, 480));
        }
        let s = meter.noise_summary_for_target(3000);
        assert!(s.active_reference_valid, "{s:?}");
        assert_eq!(s.near_silent_frames, 0, "{s:?}");
        assert_eq!(s.silent_frames, 0, "{s:?}");
        assert_eq!(s.quiet_frames, 10, "{s:?}");
        assert_eq!(s.dropout_frames, 0, "{s:?}");
        assert_eq!(s.interruption_frames, 0, "{s:?}");
        assert_eq!(s.longest_dropout_ms, 0, "{s:?}");
        assert_eq!(s.longest_interruption_ms, 0, "{s:?}");
        assert!((s.silent_ratio - 0.0).abs() < 0.001, "{s:?}");
        let ev = crate::calibration::gates::evaluate_noise(&s);
        assert!(!ev.passed);
        assert!(ev.gates.iter().find(|g| g.id == "noise_silence_max").unwrap().passed);
        assert!(ev.gates.iter().find(|g| g.id == "noise_interruptions_max").unwrap().passed);
        assert!(!ev.gates.iter().find(|g| g.id == "noise_relative_dips_max").unwrap().passed);
        assert_eq!(crate::calibration::gates::classify_noise(&s), crate::calibration::gates::NoiseClass::Limited);
        assert!(crate::calibration::gates::evaluate_noise_accepted(&s).passed);
        // Hard digital gate (true zeros) is a real technical interruption.
        let mut hard = Meter::new(30, -45.0);
        let mut seed2 = 97u64;
        for i in 0..100 {
            if (50..58).contains(&i) {
                hard.push(&vec![0.0f32; 480]);
            } else {
                hard.push(&noise_frame(&mut seed2, 0.001, 480));
            }
        }
        let h = hard.noise_summary_for_target(3000);
        assert_eq!(h.zero_frames, 8, "{h:?}");
        assert_eq!(h.silent_frames, 8, "{h:?}");
        assert_eq!(h.quiet_frames, 0, "{h:?}");
        assert_eq!(h.dropout_frames, 8, "{h:?}");
        assert_eq!(h.interruption_frames, 8, "{h:?}");
        assert_eq!(h.longest_silent_ms, 240, "{h:?}");
        assert_eq!(h.longest_interruption_ms, 240, "{h:?}");
        assert_eq!(crate::calibration::gates::classify_noise(&h), crate::calibration::gates::NoiseClass::Unsuitable);
        assert!(!crate::calibration::gates::evaluate_noise_accepted(&h).passed);
    }

    #[test]
    fn continuous_quiet_fan_noise_is_valid_and_a_quiet_room_is_not_an_error() {
        let mut meter = Meter::new(30, -45.0);
        let mut seed = 101u64;
        // Steady low-level fan noise around -101 dBFS RMS (above -120 dBFS).
        let amp = 0.000015;
        for i in 0..100 {
            let jitter = 1.0 + 0.05 * ((i % 7) as f32 - 3.0) / 3.0;
            meter.push(&noise_frame(&mut seed, amp * jitter, 480));
        }
        let s = meter.noise_summary_for_target(3000);
        assert!(s.active_reference_valid, "{s:?}");
        assert_eq!(s.active_frames, 100, "{s:?}");
        assert!((s.active_median_dbfs - (-101.0)).abs() < 2.0, "{s:?}");
        assert!(s.stability_db < 3.0, "{s:?}");
        assert_eq!(s.zero_frames, 0, "{s:?}");
        assert_eq!(s.near_silent_frames, 0, "{s:?}");
        assert_eq!(s.silent_frames, 0, "{s:?}");
        assert_eq!(s.quiet_frames, 0, "{s:?}");
        assert_eq!(s.frames_at_floor, 0, "{s:?}");
        assert_eq!(s.outlier_frames, 0, "{s:?}");
        assert_eq!(s.speech_ratio, 0.0, "{s:?}");
        let ev = crate::calibration::gates::evaluate_noise(&s);
        assert!(ev.passed, "quiet room noise must pass: {ev:?}");
        assert_eq!(crate::calibration::gates::classify_noise(&s), crate::calibration::gates::NoiseClass::Stable);
        // Live reading uses the same active reference criterion.
        let live = meter.live();
        assert!((live.speech_ratio - s.speech_ratio).abs() < 0.001, "live={live:?} sum={s:?}");
    }

    #[test]
    fn sporadic_loud_impulses_do_not_create_artificial_outliers_or_stability() {
        let mut meter = Meter::new(30, -45.0);
        let mut seed = 103u64;
        for i in 0..100 {
            let amp = if matches!(i, 20 | 44 | 77) { 0.5 } else { 0.001 };
            meter.push(&noise_frame(&mut seed, amp, 480));
        }
        let s = meter.noise_summary_for_target(3000);
        assert!(s.active_reference_valid, "{s:?}");
        assert!(s.stability_db < 6.0, "robust p90-p10 ignores 3 clicks: {s:?}");
        assert_eq!(s.outlier_frames, 3, "{s:?}");
        assert!((s.outlier_ratio - 0.03).abs() < 0.001, "{s:?}");
        assert_eq!(s.quiet_frames, 0, "{s:?}");
        assert_eq!(s.silent_frames, 0, "{s:?}");
        assert_eq!(s.interruption_frames, 0, "{s:?}");
        assert_eq!(s.speech_ratio, 0.0, "white clicks are not voiced: {s:?}");
        let ev = crate::calibration::gates::evaluate_noise(&s);
        assert!(ev.passed, "3 % outliers stay within the 5 % limit: {ev:?}");
        assert_eq!(crate::calibration::gates::classify_noise(&s), crate::calibration::gates::NoiseClass::Stable);
    }

    #[test]
    fn live_and_final_speech_ratio_use_the_same_vad_decision_and_threshold() {
        let mut meter = Meter::new(30, -45.0);
        let mut seed = 107u64;
        let mut phase = 0.0f32;
        for i in 0..100 {
            if (80..100).contains(&i) {
                // Voiced tone frames, 17 dB above the room noise.
                meter.push(&tone_frame(220.0, 0.006, 480, &mut phase));
            } else {
                meter.push(&noise_frame(&mut seed, 0.001, 480));
            }
        }
        let s = meter.noise_summary_for_target(3000);
        assert!(s.active_reference_valid, "{s:?}");
        assert!((s.speech_ratio - 0.20).abs() < 0.001, "{s:?}");
        let live = meter.live();
        assert!((live.speech_ratio - s.speech_ratio).abs() < 0.001, "live={live:?} final={s:?}");
        assert!((live.threshold_db - (s.active_median_dbfs + SPEECH_OFFSET_DB)).abs() < 0.11, "live={live:?} final={s:?}");
        assert!(live.speech_active, "last frame is voiced above threshold: {live:?}");
    }

    #[test]
    fn personal_floor_measurement_pattern_is_reproduced_without_old_artifacts() {
        let mut meter = Meter::new(30, -45.0);
        let mut seed = 109u64;
        let mut phase = 0.0f32;
        // Reproduce the shape of the personal run: 83 near-silent dither frames,
        // 4 noise frames, one impulse with peak -28.7 dBFS, 13 voiced tone frames.
        for _ in 0..83 {
            meter.push(&noise_frame(&mut seed, 5e-7, 480));
        }
        for k in 0..4 {
            let mut f = noise_frame(&mut seed, 3e-4, 480);
            if k == 0 {
                f[0] = 0.0367;
            }
            meter.push(&f);
        }
        for _ in 0..13 {
            meter.push(&tone_frame(220.0, 0.00036, 480, &mut phase));
        }
        let s = meter.noise_summary_for_target(3000);
        assert_eq!(s.received_frames, 100, "{s:?}");
        assert_eq!(s.zero_frames, 0, "dither is not an exact zero: {s:?}");
        assert_eq!(s.near_silent_frames, 83, "{s:?}");
        assert_eq!(s.silent_frames, 83, "{s:?}");
        assert!((s.silent_ratio - 0.83).abs() < 0.001, "{s:?}");
        assert!(s.p10_dbfs < -125.0 && s.p50_dbfs < -125.0, "no -100 clamp: {s:?}");
        assert!((s.peak_dbfs - (-28.7)).abs() < 0.3, "{s:?}");
        assert!(!s.active_reference_valid, "17 % active frames: {s:?}");
        assert_eq!(s.active_frames, 17, "{s:?}");
        assert!(s.outlier_ratio <= 0.02, "old 17 % outlier artifact must be gone: {s:?}");
        assert_eq!(s.speech_ratio, 0.0, "old 13 % speech inflation must be gone: {s:?}");
        assert_eq!(meter.live().speech_ratio, s.speech_ratio, "live and final match");
        let ev = crate::calibration::gates::evaluate_noise(&s);
        assert!(!ev.passed);
        assert!(ev.gates.iter().any(|g| g.id == "noise_silence_max" && !g.passed));
        assert_eq!(crate::calibration::gates::classify_noise(&s), crate::calibration::gates::NoiseClass::Unsuitable);
        let fb = ev.feedback.iter().find(|f| f.gate == "noise_silence_max").unwrap();
        assert!(fb.message.contains("nicht bestätigt"), "must not confirm a noise gate: {}", fb.message);
    }

    fn noise_at(seed: &mut u64, rms_dbfs: f32) -> Vec<f32> {
        // Uniform noise RMS = amp / sqrt(3).
        let rms = 10f32.powf(rms_dbfs / 20.0);
        noise_frame(seed, rms * 3f32.sqrt(), 480)
    }

    #[test]
    fn personal_run2_pattern_is_limited_with_warning_and_no_technical_interruptions() {
        let mut meter = Meter::new(30, -45.0);
        let mut seed = 211u64;
        // Aggregated synthetic shape of measure-noise_floor-1797773993571:
        // p10/p50/p90 ~ -86.1/-73.9/-63.2 dBFS, 3 relative dips below -88.9,
        // 6 outliers above -61.9, no zeros/near-silent/missing/speech.
        let plan: Vec<f32> = [
            vec![-92.0; 3],
            vec![-86.0; 7],
            vec![-74.0; 70],
            vec![-63.2; 14],
            vec![-58.0; 6],
        ]
        .concat();
        assert_eq!(plan.len(), 100);
        for db in plan {
            meter.push(&noise_at(&mut seed, db));
        }
        let s = meter.noise_summary_for_target(3000);
        assert!((s.p10_dbfs - (-86.1)).abs() < 1.2, "{s:?}");
        assert!((s.p50_dbfs - (-73.9)).abs() < 1.2, "{s:?}");
        assert!((s.p90_dbfs - (-63.2)).abs() < 1.2, "{s:?}");
        assert!((s.stability_db - 22.9).abs() < 1.5, "{s:?}");
        assert_eq!(s.quiet_frames, 3, "{s:?}");
        assert!((s.quiet_ratio - 0.03).abs() < 0.001, "{s:?}");
        assert_eq!(s.outlier_frames, 6, "{s:?}");
        assert!((s.outlier_ratio - 0.06).abs() < 0.001, "{s:?}");
        assert_eq!(s.zero_frames, 0, "{s:?}");
        assert_eq!(s.near_silent_frames, 0, "{s:?}");
        assert_eq!(s.silent_frames, 0, "{s:?}");
        assert_eq!(s.missing_frames, 0, "{s:?}");
        assert_eq!(s.dropout_frames, 0, "{s:?}");
        assert_eq!(s.interruption_frames, 0, "relative dips must not count as interruptions: {s:?}");
        assert_eq!(s.longest_interruption_ms, 0, "{s:?}");
        assert_eq!(s.speech_ratio, 0.0, "{s:?}");
        assert!(s.active_reference_valid, "{s:?}");
        let ev = crate::calibration::gates::evaluate_noise(&s);
        let hard_ok = ev
            .gates
            .iter()
            .filter(|g| !crate::calibration::gates::is_statistical_gate(&g.id))
            .all(|g| g.passed);
        assert!(hard_ok, "no hard failure in run2 pattern: {ev:?}");
        assert!(!ev.passed, "targets not met");
        assert!(ev.feedback.iter().any(|f| f.gate == "noise_relative_dips_max" && f.message.contains("keine technische Signalunterbrechung")));
        assert!(!ev.feedback.iter().any(|f| f.gate == "noise_interruptions_max" && !f.passed));
        assert_eq!(crate::calibration::gates::classify_noise(&s), crate::calibration::gates::NoiseClass::Limited);
        assert!(crate::calibration::gates::evaluate_noise_accepted(&s).passed);
    }

    #[test]
    fn personal_run1_pattern_is_speech_contaminated_and_has_no_warning_path() {
        let mut meter = Meter::new(30, -45.0);
        let mut seed = 223u64;
        let mut phase = 0.0f32;
        // Aggregated synthetic shape of the earlier unreported run:
        // 16 relative dips, 13 voiced tone frames above median+10 dB, ~12 % outliers.
        for _ in 0..16 {
            meter.push(&noise_at(&mut seed, -95.0));
        }
        for _ in 0..71 {
            meter.push(&noise_at(&mut seed, -74.0));
        }
        let tone_rms = 10f32.powf(-58.0 / 20.0);
        for _ in 0..13 {
            meter.push(&tone_frame(220.0, tone_rms * 2f32.sqrt(), 480, &mut phase));
        }
        let s = meter.noise_summary_for_target(3000);
        assert!((s.quiet_ratio - 0.16).abs() < 0.001, "{s:?}");
        assert!((s.speech_ratio - 0.13).abs() < 0.01, "{s:?}");
        assert!(s.outlier_ratio > 0.10, "{s:?}");
        assert_eq!(s.zero_frames, 0, "{s:?}");
        assert_eq!(s.near_silent_frames, 0, "{s:?}");
        assert_eq!(s.silent_frames, 0, "{s:?}");
        assert_eq!(s.interruption_frames, 0, "{s:?}");
        assert_eq!(crate::calibration::gates::classify_noise(&s), crate::calibration::gates::NoiseClass::Unsuitable);
        let ev = crate::calibration::gates::evaluate_noise(&s);
        assert!(ev.feedback.iter().any(|f| f.gate == "noise_speech_max" && !f.passed && f.message.contains("kein Warnpfad")));
        assert!(!crate::calibration::gates::evaluate_noise_accepted(&s).passed, "speech has no warning path");
    }
}
