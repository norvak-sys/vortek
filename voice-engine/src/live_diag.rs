//! V06B-HF02: opt-in, bounded live acoustic diagnostics.
//!
//! Off by default. When enabled via `POST /v1/voice/diagnostics` it writes one
//! JSONL file with per-frame acoustic metrics and discrete events, and
//! optionally three aligned 16 kHz WAV files (raw microphone, playback
//! reference as consumed by the AEC, AEC-cleaned capture). Recording stops
//! automatically after the requested duration (max 300 s) or when the byte /
//! sample budget is reached. Files stay on the local machine; nothing is sent
//! anywhere. All data is local and can be deleted at any time.

use hound::{SampleFormat, WavSpec, WavWriter};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const MAX_DURATION_S: u64 = 300;
const MAX_JSONL_BYTES: u64 = 64 * 1024 * 1024;
const MAX_PCM_SAMPLES: u64 = 16_000 * 450; // 450 s per channel (local only)
const RING_SAMPLES: usize = 16_000 * 2; // 2 s at 16 kHz
const DELAY_INTERVAL_S: f64 = 2.0;

pub struct FrameDiag<'a> {
    pub raw: &'a [f32],
    pub clean: &'a [f32],
    pub reference: &'a [f32],
    pub raw_dbfs: f32,
    pub residual_dbfs: f32,
    pub reference_dbfs: f32,
    pub recent_ref_dbfs: f32,
    pub echo_suppression_db: f64,
    pub reference_active: bool,
    pub near_end_suspected: bool,
    pub bypassed: bool,
    pub vad_candidate: bool,
    pub vad_in_speech: bool,
    pub vad_probability: f32,
    pub state: &'a str,
    pub turn_id: Option<&'a str>,
    pub decision: &'a str,
    pub baseline_db: Option<f32>,
    pub barge_run_ms: u32,
    pub playback_dbfs: f32,
    pub post_speech_guard: bool,
    pub erle_db: f64,
    pub measured_suppression_db: f64,
    pub echo_state: &'a str,
    pub delay_ms: i32,
}

struct DelayEstimate {
    delay_ms: f64,
    corr: f64,
    first_delay_ms: f64,
    drift_ms: f64,
    at_ms: u64,
}

struct Inner {
    dir: PathBuf,
    active: bool,
    started_ms: u64,
    started: Option<Instant>,
    until: Option<Instant>,
    duration_s: u64,
    pcm: bool,
    base: String,
    jsonl_path: Option<PathBuf>,
    wav_raw_path: Option<PathBuf>,
    wav_ref_path: Option<PathBuf>,
    wav_clean_path: Option<PathBuf>,
    jsonl: Option<BufWriter<File>>,
    wav_raw: Option<WavWriter<BufWriter<File>>>,
    wav_ref: Option<WavWriter<BufWriter<File>>>,
    wav_clean: Option<WavWriter<BufWriter<File>>>,
    jsonl_bytes: u64,
    frames: u64,
    events: u64,
    pcm_samples: u64,
    truncated_reason: Option<String>,
    ring_raw: VecDeque<f32>,
    ring_ref: VecDeque<f32>,
    delay: Option<DelayEstimate>,
    last_delay_at: Option<Instant>,
    frames_per_2s: u64,
}

pub struct LiveDiagnostics {
    inner: Mutex<Inner>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn stamp() -> String {
    // Local-ish UTC stamp that is filename-safe; exact time is in JSONL rows.
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (y, mo, d, h, mi, s) = civil_from_unix(secs);
    format!("{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}")
}

fn civil_from_unix(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rem = (secs % 86_400) as u32;
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Howard Hinnant civil_from_days.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32, h, mi, s)
}

fn to_i16(v: f32) -> i16 {
    (v.clamp(-1.0, 1.0) * 32767.0) as i16
}

fn wav_spec() -> WavSpec {
    WavSpec {
        channels: 1,
        sample_rate: 16_000,
        bits_per_sample: 16,
        sample_format: SampleFormat::Int,
    }
}

impl LiveDiagnostics {
    pub fn new(dir: PathBuf) -> Self {
        let _ = fs::create_dir_all(&dir);
        Self {
            inner: Mutex::new(Inner {
                dir,
                active: false,
                started_ms: 0,
                started: None,
                until: None,
                duration_s: 0,
                pcm: false,
                base: String::new(),
                jsonl_path: None,
                wav_raw_path: None,
                wav_ref_path: None,
                wav_clean_path: None,
                jsonl: None,
                wav_raw: None,
                wav_ref: None,
                wav_clean: None,
                jsonl_bytes: 0,
                frames: 0,
                events: 0,
                pcm_samples: 0,
                truncated_reason: None,
                ring_raw: VecDeque::new(),
                ring_ref: VecDeque::new(),
                delay: None,
                last_delay_at: None,
                frames_per_2s: 0,
            }),
        }
    }

    pub fn is_active(&self) -> bool {
        let Ok(mut g) = self.inner.lock() else { return false };
        Self::expire_if_needed(&mut g);
        g.active
    }

    fn expire_if_needed(g: &mut Inner) {
        if !g.active {
            return;
        }
        let timed_out = g.until.map(|t| Instant::now() >= t).unwrap_or(true);
        let full = g.jsonl_bytes >= MAX_JSONL_BYTES;
        if timed_out || full {
            let reason = if full { "max_bytes" } else { "duration" };
            Self::stop_locked(g, Some(reason));
        }
    }

    fn stop_locked(g: &mut Inner, reason: Option<&str>) {
        if !g.active {
            return;
        }
        let end = json!({
            "t": now_ms(),
            "type": "session_stop",
            "reason": reason.unwrap_or("api"),
            "frames": g.frames,
            "events": g.events,
            "jsonlBytes": g.jsonl_bytes,
            "pcmSamples": g.pcm_samples,
        });
        if let Some(w) = g.jsonl.as_mut() {
            let _ = writeln!(w, "{}", end);
            let _ = w.flush();
        }
        g.jsonl = None;
        if let Some(w) = g.wav_raw.take() { let _ = w.finalize(); }
        if let Some(w) = g.wav_ref.take() { let _ = w.finalize(); }
        if let Some(w) = g.wav_clean.take() { let _ = w.finalize(); }
        if let Some(r) = reason {
            g.truncated_reason = Some(r.to_string());
        }
        g.active = false;
        g.until = None;
    }

    /// Start a bounded session. `duration_s` is clamped to 1..=300. PCM WAVs
    /// are written only when `pcm` is true; they are capped at 90 s.
    pub fn start(&self, duration_s: u64, pcm: bool, meta: Value) -> Value {
        let duration_s = duration_s.clamp(1, MAX_DURATION_S);
        let Ok(mut g) = self.inner.lock() else {
            return json!({ "ok": false, "error": "diagnostics lock poisoned" });
        };
        if g.active {
            Self::stop_locked(&mut g, Some("restart"));
        }
        let _ = fs::create_dir_all(&g.dir);
        let base = format!("diag-{}", stamp());
        let jsonl_path = g.dir.join(format!("{base}.jsonl"));
        let jsonl = match File::create(&jsonl_path) {
            Ok(f) => BufWriter::with_capacity(64 * 1024, f),
            Err(e) => {
                return json!({ "ok": false, "error": format!("cannot create diagnostics file: {e}") });
            }
        };
        g.base = base.clone();
        g.active = true;
        g.started = Some(Instant::now());
        g.started_ms = now_ms();
        g.until = Some(Instant::now() + std::time::Duration::from_secs(duration_s));
        g.duration_s = duration_s;
        g.pcm = pcm;
        g.jsonl_path = Some(jsonl_path);
        g.jsonl = Some(jsonl);
        g.jsonl_bytes = 0;
        g.frames = 0;
        g.events = 0;
        g.pcm_samples = 0;
        g.truncated_reason = None;
        g.ring_raw.clear();
        g.ring_ref.clear();
        g.delay = None;
        g.last_delay_at = None;
        g.frames_per_2s = 0;
        g.wav_raw_path = None;
        g.wav_ref_path = None;
        g.wav_clean_path = None;
        if pcm {
            let raw_path = g.dir.join(format!("{base}-raw.wav"));
            let ref_path = g.dir.join(format!("{base}-ref.wav"));
            let clean_path = g.dir.join(format!("{base}-clean.wav"));
            match (
                WavWriter::create(&raw_path, wav_spec()),
                WavWriter::create(&ref_path, wav_spec()),
                WavWriter::create(&clean_path, wav_spec()),
            ) {
                (Ok(a), Ok(b), Ok(c)) => {
                    g.wav_raw = Some(a);
                    g.wav_ref = Some(b);
                    g.wav_clean = Some(c);
                    g.wav_raw_path = Some(raw_path);
                    g.wav_ref_path = Some(ref_path);
                    g.wav_clean_path = Some(clean_path);
                }
                _ => {
                    // If any WAV cannot be opened, keep JSONL-only mode but
                    // report pcm=false in the session header.
                    g.wav_raw = None;
                    g.wav_ref = None;
                    g.wav_clean = None;
                    g.pcm = false;
                }
            }
        }
        let row = json!({
            "t": g.started_ms,
            "type": "session_start",
            "durationS": duration_s,
            "pcm": g.pcm,
            "pcmLimitSamples": MAX_PCM_SAMPLES,
            "meta": meta,
        });
        let line = row.to_string();
        if let Some(w) = g.jsonl.as_mut() {
            let _ = writeln!(w, "{line}");
            let _ = w.flush();
        }
        g.jsonl_bytes += line.len() as u64 + 1;
        Self::status_locked(&g)
    }

    pub fn stop(&self) -> Value {
        let Ok(mut g) = self.inner.lock() else {
            return json!({ "ok": false, "error": "diagnostics lock poisoned" });
        };
        Self::stop_locked(&mut g, Some("api"));
        Self::status_locked(&g)
    }

    pub fn status(&self) -> Value {
        let Ok(mut g) = self.inner.lock() else {
            return json!({ "ok": false, "error": "diagnostics lock poisoned" });
        };
        Self::expire_if_needed(&mut g);
        Self::status_locked(&g)
    }

    fn status_locked(g: &Inner) -> Value {
        let remaining_ms = g
            .until
            .map(|t| t.saturating_duration_since(Instant::now()).as_millis() as u64)
            .unwrap_or(0);
        json!({
            "ok": true,
            "enabled": g.active,
            "durationS": g.duration_s,
            "remainingMs": remaining_ms,
            "pcm": g.pcm,
            "frames": g.frames,
            "events": g.events,
            "jsonlBytes": g.jsonl_bytes,
            "pcmSamples": g.pcm_samples,
            "stoppedReason": g.truncated_reason,
            "jsonlPath": g.jsonl_path.as_ref().map(|p| p.to_string_lossy().to_string()),
            "pcmFiles": {
                "raw": g.wav_raw_path.as_ref().map(|p| p.to_string_lossy().to_string()),
                "reference": g.wav_ref_path.as_ref().map(|p| p.to_string_lossy().to_string()),
                "clean": g.wav_clean_path.as_ref().map(|p| p.to_string_lossy().to_string()),
            },
            "delay": g.delay.as_ref().map(|d| json!({
                "delayMs": (d.delay_ms * 10.0).round() / 10.0,
                "correlation": (d.corr * 1000.0).round() / 1000.0,
                "firstDelayMs": (d.first_delay_ms * 10.0).round() / 10.0,
                "driftMs": (d.drift_ms * 10.0).round() / 10.0,
                "atMs": d.at_ms,
            })),
        })
    }

    fn write_line(g: &mut Inner, line: &str) {
        if let Some(w) = g.jsonl.as_mut() {
            let _ = writeln!(w, "{line}");
            g.jsonl_bytes += line.len() as u64 + 1;
            if g.jsonl_bytes % (64 * 1024) < line.len() as u64 + 1 {
                let _ = w.flush();
            }
        }
    }

    pub fn log_event(&self, kind: &str, data: Value) {
        let Ok(mut g) = self.inner.lock() else { return };
        Self::expire_if_needed(&mut g);
        if !g.active {
            return;
        }
        g.events += 1;
        let row = json!({
            "t": now_ms(),
            "type": "event",
            "event": kind,
            "data": data,
        });
        Self::write_line(&mut g, &row.to_string());
    }

    pub fn log_frame(&self, f: &FrameDiag<'_>) {
        let Ok(mut g) = self.inner.lock() else { return };
        Self::expire_if_needed(&mut g);
        if !g.active {
            return;
        }
        g.frames += 1;
        // Room/clock reference rings (16 kHz).
        let n = f.raw.len();
        if n > 0 {
            let raw_need = RING_SAMPLES.saturating_sub(g.ring_raw.capacity());
            if raw_need > 0 { g.ring_raw.reserve(raw_need); }
            let ref_need = RING_SAMPLES.saturating_sub(g.ring_ref.capacity());
            if ref_need > 0 { g.ring_ref.reserve(ref_need); }
            for i in 0..n {
                if g.ring_raw.len() == RING_SAMPLES { g.ring_raw.pop_front(); }
                g.ring_raw.push_back(f.raw[i]);
                let r = f.reference.get(i).copied().unwrap_or(0.0);
                if g.ring_ref.len() == RING_SAMPLES { g.ring_ref.pop_front(); }
                g.ring_ref.push_back(r);
            }
        }
        // PCM WAVs (bounded; one writer at a time to keep borrows simple).
        if g.pcm && g.pcm_samples < MAX_PCM_SAMPLES {
            let count = n.min((MAX_PCM_SAMPLES - g.pcm_samples) as usize);
            if count > 0 {
                let writers_ok = g.wav_raw.is_some() && g.wav_ref.is_some() && g.wav_clean.is_some();
                if writers_ok {
                    if let Some(w) = g.wav_raw.as_mut() {
                        for i in 0..count { let _ = w.write_sample(to_i16(f.raw[i])); }
                    }
                    if let Some(w) = g.wav_ref.as_mut() {
                        for i in 0..count { let _ = w.write_sample(to_i16(f.reference.get(i).copied().unwrap_or(0.0))); }
                    }
                    if let Some(w) = g.wav_clean.as_mut() {
                        for i in 0..count { let _ = w.write_sample(to_i16(f.clean.get(i).copied().unwrap_or(0.0))); }
                    }
                    g.pcm_samples += count as u64;
                } else {
                    g.pcm = false;
                }
            }
        }
        let row = json!({
            "t": now_ms(),
            "type": "frame",
            "rawDbfs": round2(f.raw_dbfs as f64),
            "residualDbfs": round2(f.residual_dbfs as f64),
            "refDbfs": round2(f.reference_dbfs as f64),
            "recentRefDbfs": round2(f.recent_ref_dbfs as f64),
            "suppressionDb": round2(f.echo_suppression_db),
            "refActive": f.reference_active,
            "nearEndSuspected": f.near_end_suspected,
            "bypassed": f.bypassed,
            "vadCandidate": f.vad_candidate,
            "vadInSpeech": f.vad_in_speech,
            "vadProb": round2(f.vad_probability as f64),
            "state": f.state,
            "turnId": f.turn_id,
            "decision": f.decision,
            "baselineDbfs": f.baseline_db.map(|v| round2(v as f64)),
            "bargeRunMs": f.barge_run_ms,
            "playbackDbfs": round2(f.playback_dbfs as f64),
            "postSpeechGuard": f.post_speech_guard,
            "erleDb": round2(f.erle_db),
            "measuredSuppressionDb": round2(f.measured_suppression_db),
            "echoState": f.echo_state,
            "aecDelayMs": f.delay_ms,
            "delay": g.delay.as_ref().map(|d| json!({
                "delayMs": (d.delay_ms * 10.0).round() / 10.0,
                "correlation": (d.corr * 1000.0).round() / 1000.0,
                "firstDelayMs": (d.first_delay_ms * 10.0).round() / 10.0,
                "driftMs": (d.drift_ms * 10.0).round() / 10.0,
            })),
        });
        Self::write_line(&mut g, &row.to_string());
        g.frames_per_2s += 1;
        let due = g
            .last_delay_at
            .map(|t| t.elapsed().as_secs_f64() >= DELAY_INTERVAL_S)
            .unwrap_or(true);
        if due && g.ring_raw.len() >= 16_000 {
            g.last_delay_at = Some(Instant::now());
            if let Some(est) = estimate_delay(&g.ring_raw, &g.ring_ref, g.delay.as_ref().map(|d| d.first_delay_ms)) {
                g.delay = Some(est);
                if let Some(d) = &g.delay {
                    let ev = json!({
                        "t": now_ms(),
                        "type": "delay",
                        "delayMs": (d.delay_ms * 10.0).round() / 10.0,
                        "correlation": (d.corr * 1000.0).round() / 1000.0,
                        "firstDelayMs": (d.first_delay_ms * 10.0).round() / 10.0,
                        "driftMs": (d.drift_ms * 10.0).round() / 10.0,
                        "windowSeconds": 2.0,
                    });
                    Self::write_line(&mut g, &ev.to_string());
                }
            }
        }
        if g.jsonl_bytes >= MAX_JSONL_BYTES {
            Self::stop_locked(&mut g, Some("max_bytes"));
        }
    }
}

fn round2(v: f64) -> f64 {
    if !v.is_finite() { return -100.0; }
    (v * 100.0).round() / 100.0
}

/// Estimate the acoustic delay between the played reference and the raw
/// microphone by normalized cross-correlation over the last ~1.9 s, decimated
/// to 4 kHz. Positive delay means the microphone lags the reference (expected
/// for loudspeaker -> room -> microphone). Delay drift is the change from the
/// first estimate in the same session.
fn estimate_delay(raw: &VecDeque<f32>, reference: &VecDeque<f32>, first: Option<f64>) -> Option<DelayEstimate> {
    let n = raw.len().min(reference.len());
    if n < 8_000 {
        return None;
    }
    const DEC: usize = 4; // 4 kHz
    let r: Vec<f32> = raw.iter().take(n).step_by(DEC).copied().collect();
    let x: Vec<f32> = reference.iter().take(n).step_by(DEC).copied().collect();
    let w = 1_000usize; // 250 ms window
    let max_lag = 1_600usize; // 400 ms
    if r.len() < w + max_lag + 8 {
        return None;
    }
    let anchor = r.len() - w - max_lag;
    let ref_seg = &x[anchor..anchor + w];
    let ref_energy: f64 = ref_seg.iter().map(|v| (*v as f64) * (*v as f64)).sum();
    if ref_energy < 1e-4 {
        return None;
    }
    let mut best_score = f64::NEG_INFINITY;
    let mut best_lag = 0usize;
    for lag in 0..=max_lag {
        let mic_seg = &r[anchor + lag..anchor + lag + w];
        let mic_energy: f64 = mic_seg.iter().map(|v| (*v as f64) * (*v as f64)).sum();
        if mic_energy < 1e-6 {
            continue;
        }
        let mut dot = 0.0_f64;
        for i in 0..w {
            dot += (ref_seg[i] as f64) * (mic_seg[i] as f64);
        }
        let score = dot / (ref_energy * mic_energy).sqrt();
        if score > best_score {
            best_score = score;
            best_lag = lag;
        }
    }
    if !best_score.is_finite() {
        return None;
    }
    // 4 kHz samples -> ms: lag * 4 / 16000 s = lag * 0.25 ms.
    let delay_ms = best_lag as f64 * (DEC as f64) * 1000.0 / 16_000.0;
    let first_delay_ms = first.unwrap_or(delay_ms);
    Some(DelayEstimate {
        delay_ms,
        corr: best_score,
        first_delay_ms,
        drift_ms: delay_ms - first_delay_ms,
        at_ms: now_ms(),
    })
}

/// Suggested directory: `<diag log dir>/diagnostics`.
pub fn default_dir(diag_log_path: &Path) -> PathBuf {
    diag_log_path
        .parent()
        .map(|p| p.join("diagnostics"))
        .unwrap_or_else(|| PathBuf::from("diagnostics"))
}
