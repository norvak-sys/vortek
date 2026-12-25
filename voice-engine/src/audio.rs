use crate::error::{VoiceError, VoiceResult};
use rustfft::{num_complex::Complex, FftPlanner};
use serde::{Deserialize, Serialize};
use std::f32::consts::PI;
use std::path::Path;

pub const TARGET_SAMPLE_RATE: u32 = 16_000;
pub const BAND_COUNT: usize = 24;
pub const DEFAULT_FRAME_MS: u32 = 30;

/// Reads a PCM WAV file (16/24/32-bit int or 32-bit float) into mono f32 samples plus sample rate.
pub fn read_wav_mono_f32(path: &Path) -> VoiceResult<(Vec<f32>, u32)> {
    let mut reader = hound::WavReader::open(path)
        .map_err(|e| VoiceError::new("audio_read_failed", format!("WAV {} nicht lesbar: {e}", path.display())))?;
    let spec = reader.spec();
    let channels = spec.channels.max(1) as usize;
    let raw: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => reader
            .samples::<f32>()
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| VoiceError::new("audio_read_failed", format!("WAV-Samples ungueltig: {e}")))?,
        hound::SampleFormat::Int => {
            let bits = spec.bits_per_sample.max(1) as i32;
            let scale = (1u32 << (bits.min(31) - 1)) as f32;
            reader
                .samples::<i32>()
                .map(|s| s.map(|v| v as f32 / scale))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| VoiceError::new("audio_read_failed", format!("WAV-Samples ungueltig: {e}")))?
        }
    };
    if raw.is_empty() {
        return Err(VoiceError::new("audio_read_failed", "WAV enthaelt keine Samples"));
    }
    let mono = if channels == 1 {
        raw
    } else {
        raw.chunks(channels)
            .map(|frame| frame.iter().copied().sum::<f32>() / channels as f32)
            .collect()
    };
    Ok((mono, spec.sample_rate))
}

/// Writes mono f32 samples as 16-bit PCM WAV.
pub fn write_wav_i16(path: &Path, samples: &[f32], sample_rate: u32) -> VoiceResult<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| {
                VoiceError::new("audio_write_failed", format!("Ordner {} nicht anlegbar: {e}", parent.display()))
            })?;
        }
    }
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec)
        .map_err(|e| VoiceError::new("audio_write_failed", format!("WAV {} nicht schreibbar: {e}", path.display())))?;
    for &sample in samples {
        let value = (sample.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        writer
            .write_sample(value)
            .map_err(|e| VoiceError::new("audio_write_failed", format!("WAV-Sample nicht schreibbar: {e}")))?;
    }
    writer
        .finalize()
        .map_err(|e| VoiceError::new("audio_write_failed", format!("WAV-Abschluss fehlgeschlagen: {e}")))
}

/// Linear interpolation resampler for complete buffers. Empty input returns empty output.
pub fn resample_linear(input: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    if input.is_empty() || from_rate == 0 || to_rate == 0 {
        return Vec::new();
    }
    if from_rate == to_rate {
        return input.to_vec();
    }
    let out_len = ((input.len() as f64) * (to_rate as f64) / (from_rate as f64)).round().max(1.0) as usize;
    let ratio = from_rate as f64 / to_rate as f64;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = i as f64 * ratio;
        let idx = pos.floor() as usize;
        let frac = (pos - idx as f64) as f32;
        let a = input.get(idx).copied().unwrap_or(0.0);
        let b = input.get(idx + 1).copied().unwrap_or(a);
        out.push(a + (b - a) * frac);
    }
    out
}

/// Stateful streaming resampler for audio callbacks.
#[derive(Debug, Clone)]
pub struct StreamResampler {
    from_rate: u32,
    to_rate: u32,
    next_src_pos: f64,
    last: Option<f32>,
    consumed_src: f64,
}

impl StreamResampler {
    pub fn new(from_rate: u32, to_rate: u32) -> Self {
        Self {
            from_rate,
            to_rate,
            next_src_pos: 0.0,
            last: None,
            consumed_src: 0.0,
        }
    }

    pub fn push(&mut self, input: &[f32]) -> Vec<f32> {
        if input.is_empty() || self.from_rate == 0 || self.to_rate == 0 {
            return Vec::new();
        }
        if self.from_rate == self.to_rate {
            return input.to_vec();
        }
        let step = self.from_rate as f64 / self.to_rate as f64;
        let mut out = Vec::new();
        let base = self.consumed_src;
        while self.next_src_pos < base + input.len() as f64 {
            let local = self.next_src_pos - base;
            let idx = local.floor() as usize;
            let frac = (local - idx as f64) as f32;
            let a = if idx == 0 {
                self.last.unwrap_or(input[0])
            } else {
                input.get(idx - 1).copied().unwrap_or(0.0)
            };
            let b = input.get(idx).copied().unwrap_or(a);
            out.push(a + (b - a) * frac);
            self.next_src_pos += step;
        }
        self.consumed_src += input.len() as f64;
        self.last = input.last().copied();
        out
    }
}

/// Analysis values computed from real PCM samples. The renderer consumes the same values.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioAnalysis {
    pub level: f32,
    pub rms_dbfs: f32,
    pub peak: f32,
    pub bass: f32,
    pub mid: f32,
    pub treble: f32,
    pub bands: Vec<f32>,
}

impl AudioAnalysis {
    pub fn silence() -> Self {
        Self {
            level: 0.0,
            rms_dbfs: -100.0,
            peak: 0.0,
            bass: 0.0,
            mid: 0.0,
            treble: 0.0,
            bands: vec![0.0; BAND_COUNT],
        }
    }
}

/// FFT based level and 24-band analyzer (50 Hz .. 8 kHz, log spaced).
pub struct AudioAnalyzer {
    smoothed_bands: Vec<f32>,
    smoothed_level: f32,
    band_edges: Vec<(f32, f32)>,
    band_centers: Vec<f32>,
}

impl Default for AudioAnalyzer {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioAnalyzer {
    pub fn new() -> Self {
        let low = 50.0_f32;
        let high = 8_000.0_f32;
        let ratio = (high / low).powf(1.0 / BAND_COUNT as f32);
        let mut edges = Vec::with_capacity(BAND_COUNT);
        let mut centers = Vec::with_capacity(BAND_COUNT);
        for i in 0..BAND_COUNT {
            let start = low * ratio.powi(i as i32);
            let end = low * ratio.powi(i as i32 + 1);
            edges.push((start, end));
            centers.push((start * end).sqrt());
        }
        Self {
            smoothed_bands: vec![0.0; BAND_COUNT],
            smoothed_level: 0.0,
            band_edges: edges,
            band_centers: centers,
        }
    }

    pub fn reset(&mut self) {
        self.smoothed_bands.fill(0.0);
        self.smoothed_level = 0.0;
    }

    pub fn analyze(&mut self, samples: &[f32], sample_rate: u32) -> AudioAnalysis {
        if samples.is_empty() || sample_rate == 0 {
            return AudioAnalysis::silence();
        }
        let n = samples.len();
        let mut sum_sq = 0.0_f64;
        let mut peak = 0.0_f32;
        for &s in samples {
            sum_sq += (s as f64) * (s as f64);
            peak = peak.max(s.abs());
        }
        let rms = (sum_sq / n as f64).sqrt() as f32;
        let rms_dbfs = if rms > 1e-6 { 20.0 * rms.log10() } else { -100.0 };
        let level_raw = ((rms_dbfs + 60.0) / 50.0).clamp(0.0, 1.0);
        self.smoothed_level += (level_raw - self.smoothed_level) * if level_raw > self.smoothed_level { 0.65 } else { 0.25 };

        let fft_len = n.next_power_of_two().max(512).min(4096);
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(fft_len);
        let mut buffer = vec![Complex { re: 0.0, im: 0.0 }; fft_len];
        let window_gain = 0.5_f32; // Hann coherent gain
        for (i, &sample) in samples.iter().enumerate() {
            let w = 0.5 - 0.5 * (2.0 * PI * i as f32 / n as f32).cos();
            buffer[i].re = sample * w;
        }
        fft.process(&mut buffer);
        let bin_hz = sample_rate as f32 / fft_len as f32;
        let max_freq = sample_rate as f32 / 2.0;
        let mut raw_bands = vec![0.0_f32; BAND_COUNT];
        for (band, &(lo, hi)) in self.band_edges.iter().enumerate() {
            let hi = hi.min(max_freq);
            let k0 = (lo / bin_hz).floor() as usize;
            let k1 = ((hi / bin_hz).ceil() as usize).min(fft_len / 2);
            if k1 <= k0 {
                // Above Nyquist for lower sample rates: keep 0.
                continue;
            }
            let mut energy = 0.0_f32;
            for k in k0..k1 {
                let mag = buffer[k].norm();
                energy += mag * mag;
            }
            // Normalize a pure sine of amplitude 1.0 to roughly 1.0.
            let amp = (energy.sqrt() * 2.0) / (fft_len as f32 * window_gain);
            let db = if amp > 1e-6 { 20.0 * amp.log10() } else { -120.0 };
            raw_bands[band] = ((db + 70.0) / 60.0).clamp(0.0, 1.0);
        }
        for (i, raw) in raw_bands.iter().enumerate() {
            let alpha = if *raw > self.smoothed_bands[i] { 0.7 } else { 0.2 };
            self.smoothed_bands[i] += (*raw - self.smoothed_bands[i]) * alpha;
        }
        let mut bass_sum = 0.0;
        let mut bass_n = 0.0;
        let mut mid_sum = 0.0;
        let mut mid_n = 0.0;
        let mut treble_sum = 0.0;
        let mut treble_n = 0.0;
        for (i, &center) in self.band_centers.iter().enumerate() {
            let value = self.smoothed_bands[i];
            if center < 250.0 {
                bass_sum += value;
                bass_n += 1.0;
            } else if center < 2_000.0 {
                mid_sum += value;
                mid_n += 1.0;
            } else {
                treble_sum += value;
                treble_n += 1.0;
            }
        }
        AudioAnalysis {
            level: self.smoothed_level,
            rms_dbfs,
            peak,
            bass: if bass_n > 0.0 { bass_sum / bass_n } else { 0.0 },
            mid: if mid_n > 0.0 { mid_sum / mid_n } else { 0.0 },
            treble: if treble_n > 0.0 { treble_sum / treble_n } else { 0.0 },
            bands: self.smoothed_bands.clone(),
        }
    }
}

/// Frame boundaries for a buffer at a given sample rate and frame duration.
pub fn frame_ranges(len: usize, sample_rate: u32, frame_ms: u32) -> Vec<(usize, usize)> {
    let frame_len = ((sample_rate as u64 * frame_ms as u64) / 1000).max(1) as usize;
    if len == 0 {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < len {
        let end = (start + frame_len).min(len);
        ranges.push((start, end));
        start = end;
    }
    ranges
}

pub fn frame_len(sample_rate: u32, frame_ms: u32) -> usize {
    ((sample_rate as u64 * frame_ms as u64) / 1000).max(1) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f32, amp: f32, sr: u32, secs: f32) -> Vec<f32> {
        let n = (sr as f32 * secs) as usize;
        (0..n)
            .map(|i| (2.0 * PI * freq * i as f32 / sr as f32).sin() * amp)
            .collect()
    }

    #[test]
    fn silence_has_zero_level_and_bands() {
        let mut analyzer = AudioAnalyzer::new();
        let frame = vec![0.0_f32; 480];
        let a = analyzer.analyze(&frame, 16_000);
        assert_eq!(a.level, 0.0);
        assert!(a.bands.iter().all(|v| *v == 0.0));
        assert!(a.rms_dbfs <= -99.0);
    }

    #[test]
    fn low_tone_is_bass_and_high_tone_is_treble() {
        let mut low = AudioAnalyzer::new();
        let low_a = low.analyze(&sine(100.0, 0.5, 16_000, 0.03), 16_000);
        let mut high = AudioAnalyzer::new();
        let high_a = high.analyze(&sine(3_000.0, 0.5, 16_000, 0.03), 16_000);
        assert!(low_a.bass > low_a.treble, "low: {:?}", low_a);
        assert!(high_a.treble > high_a.bass, "high: {:?}", high_a);
        assert!(low_a.level > 0.3);
        assert_eq!(low_a.bands.len(), BAND_COUNT);
        // The dominant band must be in the expected area.
        let low_peak = low_a.bands.iter().cloned().fold(0.0, f32::max);
        assert!(low_peak > 0.45, "low bands: {:?}", low_a.bands);
    }

    #[test]
    fn level_grows_with_amplitude() {
        let mut a = AudioAnalyzer::new();
        let quiet = a.analyze(&sine(440.0, 0.05, 16_000, 0.03), 16_000);
        let mut b = AudioAnalyzer::new();
        let loud = b.analyze(&sine(440.0, 0.6, 16_000, 0.03), 16_000);
        assert!(loud.level > quiet.level);
        assert!(loud.peak > quiet.peak);
    }

    #[test]
    fn resampler_keeps_duration_and_frequency() {
        let input = sine(440.0, 0.5, 16_000, 1.0);
        let out = resample_linear(&input, 16_000, 48_000);
        assert!((out.len() as i64 - 48_000).abs() <= 2);
        let mut analyzer = AudioAnalyzer::new();
        let a = analyzer.analyze(&out[..1440], 48_000);
        assert!(a.level > 0.3);
        let back = resample_linear(&out, 48_000, 16_000);
        assert!((back.len() as i64 - 16_000).abs() <= 2);
    }

    #[test]
    fn stream_resampler_yields_expected_length() {
        let mut rs = StreamResampler::new(48_000, 16_000);
        let input = sine(300.0, 0.4, 48_000, 0.1); // 4800 samples -> 1600 out
        let mut out = Vec::new();
        for chunk in input.chunks(480) {
            out.extend(rs.push(chunk));
        }
        assert!((out.len() as i64 - 1600).abs() <= 2, "len={}", out.len());
    }

    #[test]
    fn wav_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.wav");
        let samples = sine(440.0, 0.25, 16_000, 0.25);
        write_wav_i16(&path, &samples, 16_000).unwrap();
        let (back, sr) = read_wav_mono_f32(&path).unwrap();
        assert_eq!(sr, 16_000);
        assert_eq!(back.len(), samples.len());
        let err = (back[100] - samples[100]).abs();
        assert!(err < 1e-3);
    }

    #[test]
    fn frame_ranges_cover_everything() {
        let ranges = frame_ranges(1000, 16_000, 30);
        assert_eq!(ranges.first().unwrap(), &(0, 480));
        assert_eq!(ranges.last().unwrap().1, 1000);
    }
}
