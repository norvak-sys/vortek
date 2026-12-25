use crate::audio::{frame_len, read_wav_mono_f32, resample_linear, write_wav_i16, TARGET_SAMPLE_RATE};
use crate::echo::EchoRuntime;
use crate::error::{VoiceError, VoiceResult};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InputInfo {
    pub backend: String,
    pub device: String,
    /// "microphone" for live capture, "wav-file" for file replay, "manual" for injected frames.
    pub source: String,
    pub live: bool,
}

/// Control surface for the capture source. The engine starts capture on demand
/// (PTT, hands-free, wake-word) and stops it when no capture is needed.
pub trait InputControl: Send + Sync {
    fn info(&self) -> InputInfo;
    fn start(&self, tx: mpsc::Sender<Vec<f32>>) -> VoiceResult<()>;
    fn stop(&self);
    /// V05B-HF01: live health of this input (device present / stream error).
    fn status(&self) -> serde_json::Value {
        serde_json::json!({ "ok": true })
    }
    /// V05B-HF01: report a start failure so health does not stay green.
    fn note_error(&self, _message: &str) {}
}

/// Manual input for tests and file-driven runs; frames are injected through `EngineHandle::audio_tx`.
pub struct ManualInput {
    info: InputInfo,
    active: AtomicBool,
}

impl ManualInput {
    pub fn new(info: InputInfo) -> Self {
        Self {
            info,
            active: AtomicBool::new(false),
        }
    }

    pub fn microphone(device: impl Into<String>) -> Self {
        Self::new(InputInfo {
            backend: "manual".to_string(),
            device: device.into(),
            source: "microphone".to_string(),
            live: true,
        })
    }

    pub fn wav_file(name: impl Into<String>) -> Self {
        Self::new(InputInfo {
            backend: "wav-file".to_string(),
            device: name.into(),
            source: "wav-file".to_string(),
            live: false,
        })
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }
}

impl InputControl for ManualInput {
    fn info(&self) -> InputInfo {
        self.info.clone()
    }

    fn start(&self, _tx: mpsc::Sender<Vec<f32>>) -> VoiceResult<()> {
        self.active.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn stop(&self) {
        self.active.store(false, Ordering::SeqCst);
    }
}

/// Replays a WAV file through the pipeline when capture starts. `pace_ms = 0` sends
/// frames as fast as possible (measurements/tests); `pace_ms = 30` matches real time.
pub struct WavInput {
    samples: Vec<f32>,
    name: String,
    frame_len: usize,
    pace_ms: u64,
    task: Mutex<Option<JoinHandle<()>>>,
    finished: Arc<AtomicBool>,
}

impl WavInput {
    pub fn load(path: &PathBuf, frame_ms: u32, pace_ms: u64) -> VoiceResult<Self> {
        let (samples, sr) = read_wav_mono_f32(path)?;
        let samples = if sr == TARGET_SAMPLE_RATE {
            samples
        } else {
            resample_linear(&samples, sr, TARGET_SAMPLE_RATE)
        };
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "input.wav".to_string());
        Ok(Self {
            samples,
            name,
            frame_len: frame_len(TARGET_SAMPLE_RATE, frame_ms),
            pace_ms,
            task: Mutex::new(None),
            finished: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn duration_ms(&self) -> f64 {
        self.samples.len() as f64 * 1000.0 / TARGET_SAMPLE_RATE as f64
    }

    pub fn finished_flag(&self) -> Arc<AtomicBool> {
        self.finished.clone()
    }
}

impl InputControl for WavInput {
    fn info(&self) -> InputInfo {
        InputInfo {
            backend: "wav-file".to_string(),
            device: self.name.clone(),
            source: "wav-file".to_string(),
            live: false,
        }
    }

    fn start(&self, tx: mpsc::Sender<Vec<f32>>) -> VoiceResult<()> {
        let mut guard = self.task.lock().unwrap();
        if let Some(task) = guard.take() {
            task.abort();
        }
        let samples = self.samples.clone();
        let step = self.frame_len;
        let pace = self.pace_ms;
        let finished = self.finished.clone();
        finished.store(false, Ordering::SeqCst);
        *guard = Some(tokio::spawn(async move {
            for chunk in samples.chunks(step) {
                if tx.send(chunk.to_vec()).await.is_err() {
                    return;
                }
                if pace > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(pace)).await;
                }
            }
            finished.store(true, Ordering::SeqCst);
        }));
        Ok(())
    }

    fn stop(&self) {
        if let Some(task) = self.task.lock().unwrap().take() {
            task.abort();
        }
    }
}

/// Clearly marked synthetic test signal. It never claims to be a microphone:
/// `live = false`, `source = "synthetic"`. Used only for mock/demo runs.
pub struct ToneInput {
    frame_len: usize,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl ToneInput {
    pub fn new() -> Self {
        Self {
            frame_len: frame_len(TARGET_SAMPLE_RATE, 30),
            task: Mutex::new(None),
        }
    }
}

impl InputControl for ToneInput {
    fn info(&self) -> InputInfo {
        InputInfo {
            backend: "synthetic-tone".to_string(),
            device: "Testsignal (synthetisch, kein Mikrofon)".to_string(),
            source: "synthetic".to_string(),
            live: false,
        }
    }

    fn start(&self, tx: mpsc::Sender<Vec<f32>>) -> VoiceResult<()> {
        let mut guard = self.task.lock().unwrap();
        if let Some(task) = guard.take() {
            task.abort();
        }
        let step = self.frame_len;
        *guard = Some(tokio::spawn(async move {
            // Repeating pattern: ~1.2 s speech-like tone, ~0.8 s silence.
            // Always paced in real time so command processing is never starved.
            let pattern_samples = TARGET_SAMPLE_RATE as usize * 2;
            let voicing_samples = TARGET_SAMPLE_RATE as usize * 12 / 10;
            let mut pos: usize = 0;
            let mut buf: Vec<f32> = Vec::new();
            loop {
                while buf.len() < step {
                    let in_voice = pos < voicing_samples;
                    let t = pos as f32 / TARGET_SAMPLE_RATE as f32;
                    let sample = if in_voice {
                        let syllable = 0.6 + 0.4 * (2.0 * std::f32::consts::PI * 4.2 * t).sin();
                        let fade = (pos as f32 / 300.0).min(1.0)
                            * (((voicing_samples.saturating_sub(pos)) as f32) / 500.0).min(1.0);
                        ((2.0 * std::f32::consts::PI * 180.0 * t).sin() * 0.5
                            + (2.0 * std::f32::consts::PI * 360.0 * t).sin() * 0.25
                            + (2.0 * std::f32::consts::PI * 720.0 * t).sin() * 0.12)
                            * syllable
                            * fade
                            * 0.35
                    } else {
                        0.0
                    };
                    buf.push(sample);
                    pos = (pos + 1) % pattern_samples;
                }
                let frame: Vec<f32> = buf.drain(..step).collect();
                if tx.send(frame).await.is_err() {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            }
        }));
        Ok(())
    }

    fn stop(&self) {
        if let Some(task) = self.task.lock().unwrap().take() {
            task.abort();
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputInfo {
    pub backend: String,
    pub device: String,
    pub live: bool,
    pub mock: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackOutcome {
    Played,
    Cancelled,
}

/// CA07-D2: low-level playback signals from the audio sink. Emitted from the
/// CPAL output callback (or the file/null sink) without blocking. The engine
/// turns them into additive `voice.playback` events outside the callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackSignal {
    /// First audio sample handed to the output device for the armed turn.
    Started,
    /// The output queue just ran empty after playing samples. Not a turn end
    /// by itself; the engine decides based on producer state.
    Drained,
    /// Output device error reported from the audio path.
    Error { code: &'static str },
}

/// Non-blocking bridge between the audio callback and the engine. The callback
/// never waits on a mutex: `Started`/`Drained` use a best-effort `try_lock`
/// channel send, and terminal errors are published lock-free through atomics
/// (CA07-D6/F2) and drained by the engine for the owning turn token.
#[derive(Default)]
pub(super) struct PlaybackBridge {
    armed: AtomicBool,
    started: AtomicBool,
    turn_token: AtomicU64,
    tx: Mutex<Option<(u64, mpsc::UnboundedSender<PlaybackSignal>)>>,
    // CA07-D6 (F2): authoritative, loss-free terminal error state.
    error_pending: AtomicBool,
    error_token: AtomicU64,
    error_code_ptr: AtomicUsize,
    error_code_len: AtomicUsize,
    error_count: AtomicU64,
    dropped_started: AtomicU64,
    dropped_drained: AtomicU64,
}

impl PlaybackBridge {
    // CA07-D4B: arm/disarm are token-scoped. A stale guard from an aborted or
    // preempted turn can only disarm its own token and never clears a newer
    // turn that armed the sink afterwards.
    pub(super) fn arm(&self, tx: mpsc::UnboundedSender<PlaybackSignal>) -> u64 {
        let token = self.turn_token.fetch_add(1, Ordering::AcqRel) + 1;
        // Close callback publication while the bridge is re-armed so a stale
        // error cannot land in the new turn.
        self.armed.store(false, Ordering::Release);
        if let Ok(mut guard) = self.tx.lock() {
            self.started.store(false, Ordering::Release);
            self.error_pending.store(false, Ordering::Release);
            self.error_token.store(0, Ordering::Release);
            self.error_code_ptr.store(0, Ordering::Relaxed);
            self.error_code_len.store(0, Ordering::Relaxed);
            self.error_count.store(0, Ordering::Relaxed);
            self.dropped_started.store(0, Ordering::Relaxed);
            self.dropped_drained.store(0, Ordering::Relaxed);
            *guard = Some((token, tx));
            self.armed.store(true, Ordering::Release);
        }
        token
    }

    pub(super) fn disarm(&self, token: u64) {
        if self.turn_token.load(Ordering::Acquire) != token {
            return;
        }
        self.armed.store(false, Ordering::Release);
        if let Ok(mut guard) = self.tx.lock() {
            if guard.as_ref().map(|(t, _)| *t == token).unwrap_or(false) {
                *guard = None;
                self.started.store(false, Ordering::Release);
                self.error_pending.store(false, Ordering::Release);
                self.error_code_ptr.store(0, Ordering::Relaxed);
                self.error_code_len.store(0, Ordering::Relaxed);
            }
        }
    }

    pub(super) fn notify_started(&self) {
        if !self.armed.load(Ordering::Acquire) || self.started.load(Ordering::Acquire) {
            return;
        }
        match self.tx.try_lock() {
            Ok(guard) => {
                if let Some((_, tx)) = guard.as_ref() {
                    if !self.started.swap(true, Ordering::AcqRel) {
                        if tx.send(PlaybackSignal::Started).is_err() {
                            self.dropped_started.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
            Err(_) => {
                // Retried on the next callback; `started` was not flipped yet.
                self.dropped_started.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub(super) fn notify_drained(&self) {
        if !self.armed.load(Ordering::Acquire) || !self.started.load(Ordering::Acquire) {
            return;
        }
        match self.tx.try_lock() {
            Ok(guard) => {
                if let Some((_, tx)) = guard.as_ref() {
                    if tx.send(PlaybackSignal::Drained).is_err() {
                        self.dropped_drained.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            Err(_) => {
                self.dropped_drained.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// CA07-D6 (F2): publish a terminal error without any lock. The atomic
    /// state is bound to the currently armed turn token and is drained by the
    /// engine via `take_error`. `notify_error` therefore cannot lose an error
    /// under arm/disarm lock contention.
    pub(super) fn notify_error(&self, code: &'static str) {
        if !self.armed.load(Ordering::Acquire) {
            return;
        }
        let token = self.turn_token.load(Ordering::Acquire);
        let bytes = code.as_bytes();
        self.error_code_ptr.store(bytes.as_ptr() as usize, Ordering::Relaxed);
        self.error_code_len.store(bytes.len(), Ordering::Relaxed);
        self.error_token.store(token, Ordering::Relaxed);
        self.error_count.fetch_add(1, Ordering::AcqRel);
        self.error_pending.store(true, Ordering::Release);
        // Best-effort mirror on the turn channel; never blocks. The atomic
        // state above is the authoritative, loss-free terminal error path.
        if let Ok(guard) = self.tx.try_lock() {
            if let Some((t, tx)) = guard.as_ref() {
                if *t == token {
                    let _ = tx.send(PlaybackSignal::Error { code });
                }
            }
        }
    }

    /// CA07-D6 (F2): drain the pending terminal error once for the turn token
    /// that owns it. Stale tokens get `None`.
    pub(super) fn take_error(&self, token: u64) -> Option<&'static str> {
        if !self.armed.load(Ordering::Acquire) {
            return None;
        }
        if self.turn_token.load(Ordering::Acquire) != token {
            return None;
        }
        if !self.error_pending.swap(false, Ordering::AcqRel) {
            return None;
        }
        if self.error_token.load(Ordering::Acquire) != token {
            return None;
        }
        let ptr = self.error_code_ptr.load(Ordering::Relaxed);
        let len = self.error_code_len.load(Ordering::Relaxed);
        if ptr == 0 || len == 0 {
            return Some("audio_output_error");
        }
        // SAFETY: `notify_error` only stores pointers to bytes of a
        // `&'static str`, which stay valid for the whole program lifetime.
        let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, len) };
        match std::str::from_utf8(bytes) {
            Ok(code) => Some(code),
            Err(_) => Some("audio_output_error"),
        }
    }

    #[allow(dead_code)]
    pub(super) fn error_count(&self) -> u64 {
        self.error_count.load(Ordering::Relaxed)
    }

    #[allow(dead_code)]
    pub(super) fn dropped_started(&self) -> u64 {
        self.dropped_started.load(Ordering::Relaxed)
    }

    #[allow(dead_code)]
    pub(super) fn dropped_drained(&self) -> u64 {
        self.dropped_drained.load(Ordering::Relaxed)
    }
}

/// Synchronous playback abstraction. The pipeline calls `play_chunk` once per TTS
/// sentence segment and concurrently emits analysis frames from the same samples.
#[async_trait]
pub trait AudioSink: Send + Sync {
    fn info(&self) -> OutputInfo;
    /// Whether playback takes real wall-clock time (real output/real-time null sink).
    fn realtime(&self) -> bool;
    async fn play_chunk(
        &self,
        pcm: Vec<f32>,
        sample_rate: u32,
        cancel: &CancellationToken,
    ) -> VoiceResult<PlaybackOutcome>;
    fn stop(&self);
    /// V05B-HF01: live health of this output (stream error / device present).
    fn status(&self) -> serde_json::Value {
        serde_json::json!({ "ok": true })
    }
    /// V05B: begin a streaming utterance (real-time frame playback).
    async fn begin_stream(&self, _sample_rate: u32, _cancel: &CancellationToken) -> VoiceResult<()> {
        Ok(())
    }
    /// V05B: push one audio frame into the stream. Default delegates to
    /// `play_chunk` (sequential frame playback for file/null sinks).
    async fn push_stream(
        &self,
        pcm: Vec<f32>,
        sample_rate: u32,
        cancel: &CancellationToken,
    ) -> VoiceResult<PlaybackOutcome> {
        self.play_chunk(pcm, sample_rate, cancel).await
    }
    /// V05B: end a streaming utterance; waits for queued audio unless cancelled.
    async fn end_stream(&self, _sample_rate: u32, cancel: &CancellationToken) -> VoiceResult<PlaybackOutcome> {
        if cancel.is_cancelled() {
            self.stop();
            Ok(PlaybackOutcome::Cancelled)
        } else {
            Ok(PlaybackOutcome::Played)
        }
    }
    /// V06B-HF01: attach the AEC runtime so a real output device can feed the
    /// render reference at the exact moment samples are consumed by the device
    /// callback (instead of when they are queued by the producer).
    fn attach_echo(&self, _echo: Arc<EchoRuntime>) {}
    /// V06B-HF01: true when this sink feeds the AEC render reference itself.
    fn feeds_echo_reference(&self) -> bool {
        false
    }
    /// CA07-D2: receive non-blocking playback signals for the current turn.
    /// CA07-D4B: returns a unique token that scopes the matching disarm.
    fn arm_playback(&self, _tx: mpsc::UnboundedSender<PlaybackSignal>) -> u64 {
        0
    }
    /// CA07-D2: stop playback signals for the current turn.
    /// CA07-D4B: only disarms when `token` is still the active arm token.
    fn disarm_playback(&self, _token: u64) {}
    /// CA07-D6 (F2): poll the lock-free terminal playback error for `token`.
    /// Default `None` for sinks without an audio callback error path.
    fn take_playback_error(&self, _token: u64) -> Option<&'static str> {
        None
    }
}

/// Collects TTS audio into memory and writes one WAV at the end. Used for file-based
/// cloud runs and tests. `live = false`: it is not a speaker output.
pub struct FileSink {
    sample_rate: Mutex<Option<u32>>,
    samples: Mutex<Vec<f32>>,
    realtime: bool,
    name: String,
    mock: bool,
    playback: Arc<PlaybackBridge>,
}

impl FileSink {
    pub fn new(realtime: bool) -> Self {
        Self {
            sample_rate: Mutex::new(None),
            samples: Mutex::new(Vec::new()),
            realtime,
            name: "wav-file".to_string(),
            mock: false,
            playback: Arc::new(PlaybackBridge::default()),
        }
    }

    pub fn with_mock(mut self, mock: bool) -> Self {
        self.mock = mock;
        self
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    pub fn samples(&self) -> Vec<f32> {
        self.samples.lock().unwrap().clone()
    }

    pub fn duration_ms(&self) -> f64 {
        let sr = self.sample_rate.lock().unwrap().unwrap_or(TARGET_SAMPLE_RATE) as f64;
        self.samples.lock().unwrap().len() as f64 * 1000.0 / sr.max(1.0)
    }

    pub fn save_wav(&self, path: &PathBuf) -> VoiceResult<()> {
        let sr = self.sample_rate.lock().unwrap().unwrap_or(TARGET_SAMPLE_RATE);
        write_wav_i16(path, &self.samples.lock().unwrap(), sr)
    }
}

#[async_trait]
impl AudioSink for FileSink {
    fn info(&self) -> OutputInfo {
        OutputInfo {
            backend: "wav-file".to_string(),
            device: self.name.clone(),
            live: false,
            mock: self.mock,
        }
    }

    fn realtime(&self) -> bool {
        self.realtime
    }

    async fn play_chunk(
        &self,
        pcm: Vec<f32>,
        sample_rate: u32,
        cancel: &CancellationToken,
    ) -> VoiceResult<PlaybackOutcome> {
        if pcm.is_empty() {
            return Ok(PlaybackOutcome::Played);
        }
        if cancel.is_cancelled() {
            return Ok(PlaybackOutcome::Cancelled);
        }
        self.playback.notify_started();
        if self.realtime {
            let dur = std::time::Duration::from_secs_f64(pcm.len() as f64 / sample_rate.max(1) as f64);
            tokio::select! {
                _ = cancel.cancelled() => return Ok(PlaybackOutcome::Cancelled),
                _ = tokio::time::sleep(dur) => {}
            }
        }
        let mut sr_guard = self.sample_rate.lock().unwrap();
        let target_sr = *sr_guard.get_or_insert(sample_rate);
        let resampled;
        let data: &[f32] = if target_sr == sample_rate {
            &pcm
        } else {
            resampled = resample_linear(&pcm, sample_rate, target_sr);
            &resampled
        };
        self.samples.lock().unwrap().extend_from_slice(data);
        drop(sr_guard);
        self.playback.notify_drained();
        Ok(PlaybackOutcome::Played)
    }

    fn stop(&self) {}

    fn arm_playback(&self, tx: mpsc::UnboundedSender<PlaybackSignal>) -> u64 {
        self.playback.arm(tx)
    }

    fn disarm_playback(&self, token: u64) {
        self.playback.disarm(token);
    }

    fn take_playback_error(&self, token: u64) -> Option<&'static str> {
        self.playback.take_error(token)
    }

    async fn end_stream(&self, _sample_rate: u32, cancel: &CancellationToken) -> VoiceResult<PlaybackOutcome> {
        if cancel.is_cancelled() {
            self.stop();
            Ok(PlaybackOutcome::Cancelled)
        } else {
            self.playback.notify_drained();
            Ok(PlaybackOutcome::Played)
        }
    }
}

/// Silent sink with optional real-time pacing. Used by tests for barge-in and latency.
pub struct NullSink {
    realtime: bool,
    mock: bool,
    played_ms: Mutex<f64>,
    playback: Arc<PlaybackBridge>,
}

impl NullSink {
    pub fn new(realtime: bool) -> Self {
        Self {
            realtime,
            mock: false,
            played_ms: Mutex::new(0.0),
            playback: Arc::new(PlaybackBridge::default()),
        }
    }

    pub fn played_ms(&self) -> f64 {
        *self.played_ms.lock().unwrap()
    }
}

#[async_trait]
impl AudioSink for NullSink {
    fn info(&self) -> OutputInfo {
        OutputInfo {
            backend: "null".to_string(),
            device: "kein Ausgabegeraet".to_string(),
            live: false,
            mock: self.mock,
        }
    }

    fn realtime(&self) -> bool {
        self.realtime
    }

    async fn play_chunk(
        &self,
        pcm: Vec<f32>,
        sample_rate: u32,
        cancel: &CancellationToken,
    ) -> VoiceResult<PlaybackOutcome> {
        if cancel.is_cancelled() {
            return Ok(PlaybackOutcome::Cancelled);
        }
        let duration_ms = pcm.len() as f64 * 1000.0 / sample_rate.max(1) as f64;
        self.playback.notify_started();
        if self.realtime {
            let dur = std::time::Duration::from_secs_f64(duration_ms / 1000.0);
            tokio::select! {
                _ = cancel.cancelled() => return Ok(PlaybackOutcome::Cancelled),
                _ = tokio::time::sleep(dur) => {}
            }
        }
        *self.played_ms.lock().unwrap() += duration_ms;
        self.playback.notify_drained();
        Ok(PlaybackOutcome::Played)
    }

    fn stop(&self) {}

    fn arm_playback(&self, tx: mpsc::UnboundedSender<PlaybackSignal>) -> u64 {
        self.playback.arm(tx)
    }

    fn disarm_playback(&self, token: u64) {
        self.playback.disarm(token);
    }

    fn take_playback_error(&self, token: u64) -> Option<&'static str> {
        self.playback.take_error(token)
    }

    async fn end_stream(&self, _sample_rate: u32, cancel: &CancellationToken) -> VoiceResult<PlaybackOutcome> {
        if cancel.is_cancelled() {
            self.stop();
            Ok(PlaybackOutcome::Cancelled)
        } else {
            self.playback.notify_drained();
            Ok(PlaybackOutcome::Played)
        }
    }
}

/// Set for automated runs: no process may open a capture stream then.
pub const FORBID_LIVE_AUDIO_ENV: &str = "FERRUM_FORBID_LIVE_AUDIO";

/// Any value except unset, empty or "0" forbids live capture.
pub fn live_capture_forbidden(value: Option<&str>) -> bool {
    !matches!(value.map(str::trim), None | Some("") | Some("0"))
}

/// Creates the real Windows audio input (CPAL/WASAPI). On non-Windows targets this
/// returns an explicit error; cloud/file modes use WavInput or ToneInput.
pub fn build_platform_input(input_device: &str) -> VoiceResult<Arc<dyn InputControl>> {
    platform_audio::build_input(input_device)
}

/// Creates the real Windows audio output (CPAL/WASAPI). On non-Windows targets this
/// returns an explicit error; cloud/file modes use FileSink or NullSink.
pub fn build_platform_output(output_device: &str) -> VoiceResult<Arc<dyn AudioSink>> {
    platform_audio::build_output(output_device)
}

pub fn list_audio_devices() -> VoiceResult<serde_json::Value> {
    platform_audio::list()
}

/// CA07-D6 (F4): bounded single-producer/single-consumer sample ring for the
/// CPAL output callback.
///
/// - Producer side: serialized by `producer`, never touched by the callback.
/// - Consumer side (`pop_sample`): atomics only. It never blocks, never
///   allocates and never waits on a mutex.
/// - Bounded: capacity is fixed at stream creation. `push_locked` stops at
///   capacity (the async producer applies backpressure); `try_push` records
///   rejected samples as overflow.
/// - Underflow: `pop_sample` returns `None`; the callback outputs silence and
///   records the missing samples.
/// - Clear: `clear` advances a monotonic floor (fetch_max) so the consumer
///   skips every sample queued before the stop without locking.
pub(super) struct SampleQueue {
    slots: Box<[AtomicU32]>,
    cap: usize,
    head: AtomicUsize,
    tail: AtomicUsize,
    floor: AtomicUsize,
    producer: Mutex<()>,
    overflow_samples: AtomicU64,
    underflow_samples: AtomicU64,
    clears: AtomicU64,
}

impl SampleQueue {
    pub(super) fn new(cap: usize) -> Self {
        let cap = cap.max(1);
        let slots: Vec<AtomicU32> = (0..cap).map(|_| AtomicU32::new(0)).collect();
        Self {
            slots: slots.into_boxed_slice(),
            cap,
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            floor: AtomicUsize::new(0),
            producer: Mutex::new(()),
            overflow_samples: AtomicU64::new(0),
            underflow_samples: AtomicU64::new(0),
            clears: AtomicU64::new(0),
        }
    }

    pub(super) fn capacity(&self) -> usize {
        self.cap
    }

    fn effective_tail(&self) -> usize {
        self.tail
            .load(Ordering::Acquire)
            .max(self.floor.load(Ordering::Acquire))
    }

    pub(super) fn queued_samples(&self) -> usize {
        self.head
            .load(Ordering::Acquire)
            .saturating_sub(self.effective_tail())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.queued_samples() == 0
    }

    /// Serialize producers (engine side only; the audio callback never takes
    /// this lock).
    pub(super) fn producer_lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.producer.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Producer: enqueue `mono` samples interleaved to `channels`. Caller must
    /// hold `producer_lock`. Returns how many mono samples were stored; the
    /// rest did not fit in the bounded ring (caller waits and retries).
    pub(super) fn push_locked(&self, mono: &[f32], channels: usize) -> usize {
        let channels = channels.max(1);
        if mono.is_empty() {
            return 0;
        }
        let mut h = self.head.load(Ordering::Relaxed);
        let mut done = 0usize;
        for &sample in mono {
            if h.saturating_sub(self.effective_tail()) + channels > self.cap {
                break;
            }
            let bits = sample.to_bits();
            for _ in 0..channels {
                self.slots[h % self.cap].store(bits, Ordering::Relaxed);
                h += 1;
            }
            done += 1;
        }
        self.head.store(h, Ordering::Release);
        done
    }

    /// Non-blocking producer attempt that records overflow instead of
    /// retrying. Used by tests and as explicit drop accounting.
    #[allow(dead_code)]
    pub(super) fn try_push(&self, mono: &[f32], channels: usize) -> usize {
        let channels = channels.max(1);
        let _guard = self.producer_lock();
        let pushed = self.push_locked(mono, channels);
        if pushed < mono.len() {
            self.overflow_samples
                .fetch_add(((mono.len() - pushed) * channels) as u64, Ordering::Relaxed);
        }
        pushed
    }

    /// Clear every queued sample. Safe to call from the engine/producer side
    /// while the callback pops concurrently; the callback skips the cleared
    /// range through the monotonic floor.
    pub(super) fn clear(&self) {
        let _guard = self.producer_lock();
        let head = self.head.load(Ordering::Acquire);
        self.floor.fetch_max(head, Ordering::AcqRel);
        self.clears.fetch_add(1, Ordering::Relaxed);
    }

    /// Consumer (audio callback): pop one sample, never blocking. Returns
    /// `None` on underflow or when the queued range was cleared.
    pub(super) fn pop_sample(&self) -> Option<f32> {
        loop {
            let t = self.tail.load(Ordering::Relaxed);
            let floor = self.floor.load(Ordering::Acquire);
            if t < floor {
                self.tail.store(floor, Ordering::Relaxed);
                continue;
            }
            let h = self.head.load(Ordering::Acquire);
            if h == t {
                return None;
            }
            let bits = self.slots[t % self.cap].load(Ordering::Relaxed);
            let floor_after = self.floor.load(Ordering::Acquire);
            if t < floor_after {
                // A stop()/clear() won the race against this sample; drop it
                // and continue with the next live sample.
                self.tail.store(t + 1, Ordering::Relaxed);
                continue;
            }
            self.tail.store(t + 1, Ordering::Release);
            return Some(f32::from_bits(bits));
        }
    }

    pub(super) fn record_underflow(&self, missing_samples: u64) {
        if missing_samples > 0 {
            self.underflow_samples
                .fetch_add(missing_samples, Ordering::Relaxed);
        }
    }

    pub(super) fn overflow_samples(&self) -> u64 {
        self.overflow_samples.load(Ordering::Relaxed)
    }

    pub(super) fn underflow_samples(&self) -> u64 {
        self.underflow_samples.load(Ordering::Relaxed)
    }

    pub(super) fn clears(&self) -> u64 {
        self.clears.load(Ordering::Relaxed)
    }
}

/// CA07-D6 (F4): bounded lock-free handoff of the AEC render reference from
/// the CPAL callback to a dedicated worker thread. The callback only pushes
/// atomics; `EchoRuntime::push_render` (which locks the echo core and
/// resamples) runs on the worker thread, outside the audio callback.
pub(super) struct EchoFeeder {
    slots: Box<[AtomicU32]>,
    cap: usize,
    head: AtomicUsize,
    tail: AtomicUsize,
    floor: AtomicUsize,
    dropped_samples: AtomicU64,
    pub(super) shutdown: AtomicBool,
}

impl EchoFeeder {
    pub(super) fn new(cap: usize) -> Self {
        let cap = cap.max(1);
        let slots: Vec<AtomicU32> = (0..cap).map(|_| AtomicU32::new(0)).collect();
        Self {
            slots: slots.into_boxed_slice(),
            cap,
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            floor: AtomicUsize::new(0),
            dropped_samples: AtomicU64::new(0),
            shutdown: AtomicBool::new(false),
        }
    }

    fn effective_tail(&self) -> usize {
        self.tail
            .load(Ordering::Acquire)
            .max(self.floor.load(Ordering::Acquire))
    }

    /// Callback side: enqueue mono frames. Lock-free and allocation-free.
    #[allow(dead_code)]
    pub(super) fn push(&self, samples: &[f32]) -> usize {
        let mut h = self.head.load(Ordering::Relaxed);
        let mut done = 0usize;
        for &sample in samples {
            if h.saturating_sub(self.effective_tail()) >= self.cap {
                break;
            }
            self.slots[h % self.cap].store(sample.to_bits(), Ordering::Relaxed);
            h += 1;
            done += 1;
        }
        self.head.store(h, Ordering::Release);
        if done < samples.len() {
            self.dropped_samples
                .fetch_add((samples.len() - done) as u64, Ordering::Relaxed);
        }
        done
    }

    /// Worker side: drain up to `max` mono samples into `out`.
    pub(super) fn drain_into(&self, out: &mut Vec<f32>, max: usize) -> usize {
        let mut n = 0usize;
        while n < max {
            match self.pop_sample() {
                Some(v) => {
                    out.push(v);
                    n += 1;
                }
                None => break,
            }
        }
        n
    }

    fn pop_sample(&self) -> Option<f32> {
        loop {
            let t = self.tail.load(Ordering::Relaxed);
            let floor = self.floor.load(Ordering::Acquire);
            if t < floor {
                self.tail.store(floor, Ordering::Relaxed);
                continue;
            }
            let h = self.head.load(Ordering::Acquire);
            if h == t {
                return None;
            }
            let bits = self.slots[t % self.cap].load(Ordering::Relaxed);
            let floor_after = self.floor.load(Ordering::Acquire);
            if t < floor_after {
                self.tail.store(t + 1, Ordering::Relaxed);
                continue;
            }
            self.tail.store(t + 1, Ordering::Release);
            return Some(f32::from_bits(bits));
        }
    }

    /// Drop queued reference frames (stop/cancel); safe from any thread.
    pub(super) fn clear(&self) {
        let head = self.head.load(Ordering::Acquire);
        self.floor.fetch_max(head, Ordering::AcqRel);
    }

    pub(super) fn dropped_samples(&self) -> u64 {
        self.dropped_samples.load(Ordering::Relaxed)
    }
}

#[cfg(windows)]
mod platform_audio {
    use super::*;
    use crate::diag;
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{Device, SampleFormat, Stream, StreamConfig};
    use std::sync::OnceLock;

    /// Resolves the actual device name for the live UI. An empty selection
    /// prefers the Sony INZONE H3 headset when it is connected and otherwise
    /// the Windows default device (V05B-HF01 requirement).
    fn resolve_device_name(query: &str, output: bool) -> (bool, String) {
        let host = cpal::default_host();
        let names: Vec<String> = if output {
            host.output_devices()
                .map(|it| it.map(|d| d.to_string()).collect())
                .unwrap_or_default()
        } else {
            host.input_devices()
                .map(|it| it.map(|d| d.to_string()).collect())
                .unwrap_or_default()
        };
        let q = query.trim().to_lowercase();
        if names.is_empty() {
            return (
                false,
                if output { "kein Ausgabegeraet erkannt" } else { "kein Mikrofon erkannt" }.to_string(),
            );
        }
        if q.is_empty() {
            if let Some(name) = names.iter().find(|n| n.to_lowercase().contains("inzone h3")) {
                return (true, name.clone());
            }
            let default_name = if output {
                host.default_output_device().map(|d| d.to_string())
            } else {
                host.default_input_device().map(|d| d.to_string())
            };
            if let Some(name) = default_name {
                return (true, name);
            }
            return (true, names[0].clone());
        }
        if let Some(name) = names.iter().find(|n| n.to_lowercase().contains(&q)) {
            return (true, name.clone());
        }
        (false, query.trim().to_string())
    }

    fn pick_device(host: &cpal::Host, output: bool, query: &str) -> VoiceResult<(Device, String)> {
        let q = query.trim().to_lowercase();
        let devices: Vec<Device> = if output {
            host.output_devices()
                .map_err(|e| VoiceError::provider("audio", format!("Ausgabegeraete nicht lesbar: {e}")))?
                .collect()
        } else {
            host.input_devices()
                .map_err(|e| VoiceError::provider("audio", format!("Eingabegeraete nicht lesbar: {e}")))?
                .collect()
        };
        if !output && devices.is_empty() {
            return Err(VoiceError::provider(
                "audio",
                "Kein Mikrofon erkannt. Bitte ein Mikrofon anschliessen oder in Windows unter Datenschutz > Mikrofon freigeben.",
            ));
        }
        if q.is_empty() {
            // Prefer Sony INZONE H3 explicitly; otherwise Windows default; else first device.
            if let Some(dev) = devices.iter().find(|d| d.to_string().to_lowercase().contains("inzone h3")) {
                return Ok((dev.clone(), dev.to_string()));
            }
            let default_device = if output {
                host.default_output_device()
            } else {
                host.default_input_device()
            };
            if let Some(dev) = default_device {
                let name = dev.to_string();
                return Ok((dev, name));
            }
            if let Some(dev) = devices.into_iter().next() {
                let name = dev.to_string();
                return Ok((dev, name));
            }
            return Err(VoiceError::provider("audio", "Kein Ausgabegeraet erkannt"));
        }
        for dev in devices {
            let name = dev.to_string();
            if name.to_lowercase().contains(&q) {
                return Ok((dev, name));
            }
        }
        Err(VoiceError::provider(
            "audio",
            format!("Kein Audiogeraet passt auf '{}'", query),
        ))
    }

    struct ActiveCapture {
        stream: Stream,
        task: JoinHandle<()>,
    }

    fn now_ms_u64() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    const AUDIO_DIAG_CAPACITY: usize = 64;

    pub(super) struct AudioDiagMsg {
        pub(super) output: bool,
        pub(super) device: Arc<str>,
        pub(super) error: cpal::Error,
        pub(super) count: u64,
        pub(super) dropped: u64,
        pub(super) last_error: Arc<Mutex<Option<String>>>,
    }

    static AUDIO_DIAG_TX: OnceLock<mpsc::Sender<AudioDiagMsg>> = OnceLock::new();

    /// CA07-D6 (F3): bounded, non-blocking diagnostic handoff for the audio
    /// callbacks. File I/O, log rotation and string formatting run on a
    /// dedicated worker thread (`audio-diag`), never inside a callback.
    fn audio_diag_sender() -> mpsc::Sender<AudioDiagMsg> {
        AUDIO_DIAG_TX
            .get_or_init(|| {
                let (tx, mut rx) = mpsc::channel::<AudioDiagMsg>(AUDIO_DIAG_CAPACITY);
                let _ = std::thread::Builder::new()
                    .name("audio-diag".to_string())
                    .spawn(move || {
                        while let Some(msg) = rx.blocking_recv() {
                            let (component, label) = if msg.output {
                                ("audio-output", "CPAL-Ausgabefehler")
                            } else {
                                ("audio-input", "CPAL-Eingabefehler")
                            };
                            let detail = msg.error.to_string();
                            let base = format!("{label} ({}): {detail}", msg.device);
                            let line = format!(
                                "{base} [count={} dropped={}]",
                                msg.count, msg.dropped
                            );
                            diag::error(component, &line);
                            if let Ok(mut guard) = msg.last_error.lock() {
                                *guard = Some(base);
                            }
                        }
                    });
                tx
            })
            .clone()
    }

    #[derive(Clone)]
    pub(super) struct AudioDiagSink {
        tx: mpsc::Sender<AudioDiagMsg>,
        dropped_total: Arc<AtomicU64>,
        dropped_pending: Arc<AtomicU64>,
    }

    impl AudioDiagSink {
        fn new(dropped_total: Arc<AtomicU64>, dropped_pending: Arc<AtomicU64>) -> Self {
            Self {
                tx: audio_diag_sender(),
                dropped_total,
                dropped_pending,
            }
        }

        #[allow(dead_code)]
        pub(super) fn with_sender(
            tx: mpsc::Sender<AudioDiagMsg>,
            dropped_total: Arc<AtomicU64>,
            dropped_pending: Arc<AtomicU64>,
        ) -> Self {
            Self {
                tx,
                dropped_total,
                dropped_pending,
            }
        }

        /// Callback side: `try_send` on the bounded channel. On overload the
        /// diagnostic is dropped and counted; the callback never waits.
        pub(super) fn send_error(
            &self,
            output: bool,
            device: &Arc<str>,
            error: cpal::Error,
            count: u64,
            last_error: Arc<Mutex<Option<String>>>,
        ) {
            let dropped = self.dropped_pending.swap(0, Ordering::Relaxed);
            let msg = AudioDiagMsg {
                output,
                device: device.clone(),
                error,
                count,
                dropped,
                last_error,
            };
            if let Err(mpsc::error::TrySendError::Full(msg)) = self.tx.try_send(msg) {
                self.dropped_total.fetch_add(1, Ordering::Relaxed);
                self.dropped_pending
                    .fetch_add(msg.dropped + 1, Ordering::Relaxed);
            }
        }
    }

    pub struct CpalInput {
        query: String,
        active: Mutex<Option<ActiveCapture>>,
        failed: Arc<AtomicBool>,
        last_error: Arc<Mutex<Option<String>>>,
        /// V06B-HF02: last received capture callback timestamp (ms). CPAL/WASAPI
        /// can report a transient "buffer underrun or overrun" while frames keep
        /// arriving; that must not tear down the stream and reset the AEC.
        last_frame_ms: Arc<AtomicU64>,
        error_count: Arc<AtomicU64>,
        last_error_log_ms: Arc<AtomicU64>,
        diag_dropped: Arc<AtomicU64>,
        diag_dropped_pending: Arc<AtomicU64>,
    }

    impl CpalInput {
        pub fn new(query: &str) -> Self {
            Self {
                query: query.trim().to_string(),
                active: Mutex::new(None),
                failed: Arc::new(AtomicBool::new(false)),
                last_error: Arc::new(Mutex::new(None)),
                last_frame_ms: Arc::new(AtomicU64::new(0)),
                error_count: Arc::new(AtomicU64::new(0)),
                last_error_log_ms: Arc::new(AtomicU64::new(0)),
                diag_dropped: Arc::new(AtomicU64::new(0)),
                diag_dropped_pending: Arc::new(AtomicU64::new(0)),
            }
        }

        /// A stream counts as alive while frames keep arriving. Only a stall
        /// (no callback for >3 s) triggers the supervisor recovery path.
        fn stream_alive(&self) -> bool {
            let active = self.active.lock().map(|g| g.is_some()).unwrap_or(false);
            if !active {
                return true;
            }
            let last = self.last_frame_ms.load(Ordering::Relaxed);
            last > 0 && now_ms_u64().saturating_sub(last) <= 3_000
        }
    }

    impl InputControl for CpalInput {
        fn info(&self) -> InputInfo {
            let (available, device) = resolve_device_name(&self.query, false);
            let failed = self.failed.load(Ordering::SeqCst);
            InputInfo {
                backend: "cpal-wasapi".to_string(),
                device,
                source: "microphone".to_string(),
                live: available && !failed,
            }
        }

        fn status(&self) -> serde_json::Value {
            let (available, device) = resolve_device_name(&self.query, false);
            let failed = self.failed.load(Ordering::SeqCst);
            let alive = self.stream_alive();
            let last_error = self.last_error.lock().unwrap().clone();
            let last_frame = self.last_frame_ms.load(Ordering::Relaxed);
            let age_ms = if last_frame > 0 { Some(now_ms_u64().saturating_sub(last_frame)) } else { None };
            serde_json::json!({
                "ok": available && !failed && alive,
                "device": device,
                "available": available,
                "streamOk": !failed && alive,
                "streaming": alive,
                "lastFrameAgeMs": age_ms,
                "transientErrors": self.error_count.load(Ordering::Relaxed),
                "diagDropped": self.diag_dropped.load(Ordering::Relaxed),
                "detail": if !available { Some("Audiogeraet nicht gefunden (abgezogen?)".to_string()) } else if failed { last_error.clone().or_else(|| Some("Audio-Stream-Fehler".to_string())) } else if !alive { Some("Mikrofon liefert seit >3 s keine Audiobloecke".to_string()) } else { None },
            })
        }

        fn note_error(&self, message: &str) {
            self.failed.store(true, Ordering::SeqCst);
            *self.last_error.lock().unwrap() = Some(message.to_string());
        }

        fn start(&self, tx: mpsc::Sender<Vec<f32>>) -> VoiceResult<()> {
            let mut guard = self.active.lock().unwrap();
            if guard.is_some() {
                return Ok(());
            }
            if super::live_capture_forbidden(std::env::var(super::FORBID_LIVE_AUDIO_ENV).ok().as_deref()) {
                return Err(VoiceError::provider(
                    "audio",
                    "Mikrofonzugriff ist per FERRUM_FORBID_LIVE_AUDIO gesperrt (Test-/Diagnoselauf).",
                ));
            }
            let host = cpal::default_host();
            let (device, device_name) = pick_device(&host, false, &self.query)?;
            let supported = device.default_input_config().map_err(|e| {
                VoiceError::provider("audio", format!("Kein Eingabeformat fuer {device_name}: {e}"))
            })?;
            let sample_format = supported.sample_format();
            let config: StreamConfig = supported.into();
            let in_rate = config.sample_rate;
            let channels = (config.channels as usize).max(1);
            let (raw_tx, mut raw_rx) = mpsc::unbounded_channel::<Vec<f32>>();
            self.failed.store(false, Ordering::SeqCst);
            *self.last_error.lock().unwrap() = None;
            self.error_count.store(0, Ordering::Relaxed);
            self.last_error_log_ms.store(0, Ordering::Relaxed);
            self.diag_dropped.store(0, Ordering::Relaxed);
            self.diag_dropped_pending.store(0, Ordering::Relaxed);
            let err_msg = self.last_error.clone();
            let frame_cb = self.last_frame_ms.clone();
            let err_count_cb = self.error_count.clone();
            let err_log_cb = self.last_error_log_ms.clone();
            let diag_sink = AudioDiagSink::new(
                self.diag_dropped.clone(),
                self.diag_dropped_pending.clone(),
            );
            let device_cb: Arc<str> = Arc::from(device_name.as_str());
            let err_fn = move |err: cpal::Error| {
                // V06B-HF02: CPAL/WASAPI emits "A buffer underrun or overrun
                // occurred" on the real USB device while frames keep
                // arriving. Tearing the stream down on every callback reset the
                // AEC once per second and produced uncancelled echo bursts.
                // Keep the stream; the frame watchdog (stream_alive) recovers
                // only when frames actually stop for >3 s.
                // CA07-D6 (F3): no mutex, no allocation, no file I/O here.
                let count = err_count_cb.fetch_add(1, Ordering::Relaxed) + 1;
                let now = now_ms_u64();
                let last_log = err_log_cb.load(Ordering::Relaxed);
                if now.saturating_sub(last_log) >= 5_000 {
                    err_log_cb.store(now, Ordering::Relaxed);
                    diag_sink.send_error(false, &device_cb, err, count, err_msg.clone());
                }
            };

            let stream = match sample_format {
                SampleFormat::F32 => {
                    let raw_tx_cb = raw_tx.clone();
                    let frame_cb = frame_cb.clone();
                    device.build_input_stream(
                        config,
                        move |data: &[f32], _| {
                            frame_cb.store(now_ms_u64(), Ordering::Relaxed);
                            let mono: Vec<f32> = data
                                .chunks(channels)
                                .map(|frame| frame.iter().copied().sum::<f32>() / channels as f32)
                                .collect();
                            let _ = raw_tx_cb.send(mono);
                        },
                        err_fn,
                        None,
                    )
                }
                SampleFormat::I16 => {
                    let raw_tx_cb = raw_tx.clone();
                    let frame_cb = frame_cb.clone();
                    device.build_input_stream(
                        config,
                        move |data: &[i16], _| {
                            frame_cb.store(now_ms_u64(), Ordering::Relaxed);
                            let mono: Vec<f32> = data
                                .chunks(channels)
                                .map(|frame| {
                                    frame.iter().map(|s| *s as f32 / 32768.0).sum::<f32>() / channels as f32
                                })
                                .collect();
                            let _ = raw_tx_cb.send(mono);
                        },
                        err_fn,
                        None,
                    )
                }
                SampleFormat::U16 => {
                    let raw_tx_cb = raw_tx.clone();
                    let frame_cb = frame_cb.clone();
                    device.build_input_stream(
                        config,
                        move |data: &[u16], _| {
                            frame_cb.store(now_ms_u64(), Ordering::Relaxed);
                            let mono: Vec<f32> = data
                                .chunks(channels)
                                .map(|frame| {
                                    frame
                                        .iter()
                                        .map(|s| (*s as f32 - 32768.0) / 32768.0)
                                        .sum::<f32>()
                                        / channels as f32
                                })
                                .collect();
                            let _ = raw_tx_cb.send(mono);
                        },
                        err_fn,
                        None,
                    )
                }
                other => {
                    return Err(VoiceError::provider(
                        "audio",
                        format!("Nicht unterstuetztes Eingabe-Sampleformat: {other:?}"),
                    ));
                }
            }
            .map_err(|e| VoiceError::provider("audio", format!("Mikrofonstream nicht anlegbar: {e}")))?;
            stream
                .play()
                .map_err(|e| VoiceError::provider("audio", format!("Mikrofonstream startet nicht: {e}")))?;
            self.last_frame_ms.store(now_ms_u64(), Ordering::Relaxed);

            let step = frame_len(TARGET_SAMPLE_RATE, 30);
            let task = tokio::spawn(async move {
                let mut resampler = crate::audio::StreamResampler::new(in_rate, TARGET_SAMPLE_RATE);
                let mut pending: Vec<f32> = Vec::new();
                while let Some(raw) = raw_rx.recv().await {
                    pending.extend(resampler.push(&raw));
                    while pending.len() >= step {
                        let frame: Vec<f32> = pending.drain(..step).collect();
                        if tx.send(frame).await.is_err() {
                            return;
                        }
                    }
                }
            });
            *guard = Some(ActiveCapture { stream, task });
            Ok(())
        }

        fn stop(&self) {
            if let Some(active) = self.active.lock().unwrap().take() {
                drop(active.stream);
                active.task.abort();
            }
            self.last_frame_ms.store(0, Ordering::Relaxed);
        }
    }

    pub struct CpalOutput {
        device_name: String,
        sample_rate: u32,
        channels: usize,
        /// CA07-D6 (F4): bounded lock-free sample queue; the callback never
        /// takes a mutex.
        queue: Arc<SampleQueue>,
        /// V06B-HF01: AEC runtime fed from the real output callback.
        echo_slot: Arc<Mutex<Option<Arc<EchoRuntime>>>>,
        /// CA07-D6 (F4): callback -> worker handoff for the AEC reference.
        echo_feeder: Arc<EchoFeeder>,
        echo_worker: Mutex<Option<std::thread::JoinHandle<()>>>,
        _stream: Mutex<Option<Stream>>,
        failed: Arc<AtomicBool>,
        last_error: Arc<Mutex<Option<String>>>,
        error_count: Arc<AtomicU64>,
        diag_dropped: Arc<AtomicU64>,
        /// CA07-D2/D6: non-blocking playback signal bridge fed by the output callback.
        playback: Arc<PlaybackBridge>,
    }

    fn echo_feeder_worker(
        feeder: Arc<EchoFeeder>,
        slot: Arc<Mutex<Option<Arc<EchoRuntime>>>>,
        sample_rate: u32,
    ) {
        let mut buf: Vec<f32> = Vec::with_capacity(4096);
        while !feeder.shutdown.load(Ordering::Acquire) {
            buf.clear();
            let n = feeder.drain_into(&mut buf, 4096);
            if n == 0 {
                std::thread::sleep(std::time::Duration::from_millis(1));
                continue;
            }
            if let Ok(guard) = slot.lock() {
                if let Some(echo) = guard.as_ref() {
                    echo.push_render(&buf, sample_rate);
                }
            }
        }
    }

    impl Drop for CpalOutput {
        fn drop(&mut self) {
            if let Ok(mut stream) = self._stream.lock() {
                let _ = stream.take();
            }
            self.echo_feeder.shutdown.store(true, Ordering::Release);
            if let Ok(mut worker) = self.echo_worker.lock() {
                if let Some(handle) = worker.take() {
                    let _ = handle.join();
                }
            }
        }
    }

    impl CpalOutput {
        pub fn new(query: &str) -> VoiceResult<Self> {
            let host = cpal::default_host();
            let (device, device_name) = pick_device(&host, true, query)?;
            let supported = device.default_output_config().map_err(|e| {
                VoiceError::provider("audio", format!("Kein Ausgabeformat fuer {device_name}: {e}"))
            })?;
            let sample_format = supported.sample_format();
            let config: StreamConfig = supported.into();
            let sample_rate = config.sample_rate;
            let channels = (config.channels as usize).max(1);
            // CA07-D6 (F4): bounded queue, 2 s of audio as hard cap.
            let queue_capacity = (sample_rate as usize)
                .saturating_mul(channels)
                .saturating_mul(2)
                .max(channels);
            let queue = Arc::new(SampleQueue::new(queue_capacity));
            let echo_slot: Arc<Mutex<Option<Arc<EchoRuntime>>>> = Arc::new(Mutex::new(None));
            let echo_feeder = Arc::new(EchoFeeder::new(
                (sample_rate as usize).saturating_mul(2).max(1),
            ));
            let failed = Arc::new(AtomicBool::new(false));
            let last_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
            let error_count = Arc::new(AtomicU64::new(0));
            let diag_dropped = Arc::new(AtomicU64::new(0));
            let diag_dropped_pending = Arc::new(AtomicU64::new(0));
            let playback = Arc::new(PlaybackBridge::default());
            let failed_cb = failed.clone();
            let err_msg = last_error.clone();
            let playback_err = playback.clone();
            let err_count_cb = error_count.clone();
            let device_cb: Arc<str> = Arc::from(device_name.as_str());
            let diag_sink = AudioDiagSink::new(
                diag_dropped.clone(),
                diag_dropped_pending.clone(),
            );
            let err_fn = move |err: cpal::Error| {
                failed_cb.store(true, Ordering::SeqCst);
                let count = err_count_cb.fetch_add(1, Ordering::AcqRel) + 1;
                // CA07-D6 (F2): lock-free, loss-free terminal error publication.
                playback_err.notify_error("audio_output_error");
                // CA07-D6 (F3): bounded non-blocking handoff; file I/O,
                // rotation and formatting run on the diag worker thread.
                diag_sink.send_error(true, &device_cb, err, count, err_msg.clone());
            };

            let stream = match sample_format {
                SampleFormat::F32 => {
                    let queue_cb = queue.clone();
                    let echo_cb = echo_feeder.clone();
                    let playback_cb = playback.clone();
                    let mut mono: Vec<f32> = Vec::with_capacity(8192);
                    device.build_output_stream(
                        config,
                        move |data: &mut [f32], _| {
                            mono.clear();
                            let mut popped = false;
                            let mut missing = 0u64;
                            for chunk in data.chunks_mut(channels) {
                                let mut first = 0.0_f32;
                                for (ci, slot) in chunk.iter_mut().enumerate() {
                                    let v = match queue_cb.pop_sample() {
                                        Some(v) => {
                                            popped = true;
                                            v.clamp(-1.0, 1.0)
                                        }
                                        None => {
                                            missing += 1;
                                            0.0
                                        }
                                    };
                                    if ci == 0 {
                                        first = v;
                                    }
                                    *slot = v;
                                }
                                mono.push(first);
                            }
                            if missing > 0 {
                                queue_cb.record_underflow(missing);
                            }
                            let drained = popped && queue_cb.is_empty();
                            if popped {
                                playback_cb.notify_started();
                                echo_cb.push(&mono);
                                if drained {
                                    playback_cb.notify_drained();
                                }
                            }
                        },
                        err_fn,
                        None,
                    )
                }
                SampleFormat::I16 => {
                    let queue_cb = queue.clone();
                    let echo_cb = echo_feeder.clone();
                    let playback_cb = playback.clone();
                    let mut mono: Vec<f32> = Vec::with_capacity(8192);
                    device.build_output_stream(
                        config,
                        move |data: &mut [i16], _| {
                            mono.clear();
                            let mut popped = false;
                            let mut missing = 0u64;
                            for chunk in data.chunks_mut(channels) {
                                let mut first = 0.0_f32;
                                for (ci, slot) in chunk.iter_mut().enumerate() {
                                    let v = match queue_cb.pop_sample() {
                                        Some(v) => {
                                            popped = true;
                                            v.clamp(-1.0, 1.0)
                                        }
                                        None => {
                                            missing += 1;
                                            0.0
                                        }
                                    };
                                    if ci == 0 {
                                        first = v;
                                    }
                                    *slot = (v * 32767.0) as i16;
                                }
                                mono.push(first);
                            }
                            if missing > 0 {
                                queue_cb.record_underflow(missing);
                            }
                            let drained = popped && queue_cb.is_empty();
                            if popped {
                                playback_cb.notify_started();
                                echo_cb.push(&mono);
                                if drained {
                                    playback_cb.notify_drained();
                                }
                            }
                        },
                        err_fn,
                        None,
                    )
                }
                SampleFormat::U16 => {
                    let queue_cb = queue.clone();
                    let echo_cb = echo_feeder.clone();
                    let playback_cb = playback.clone();
                    let mut mono: Vec<f32> = Vec::with_capacity(8192);
                    device.build_output_stream(
                        config,
                        move |data: &mut [u16], _| {
                            mono.clear();
                            let mut popped = false;
                            let mut missing = 0u64;
                            for chunk in data.chunks_mut(channels) {
                                let mut first = 0.0_f32;
                                for (ci, slot) in chunk.iter_mut().enumerate() {
                                    let v = match queue_cb.pop_sample() {
                                        Some(v) => {
                                            popped = true;
                                            v.clamp(-1.0, 1.0)
                                        }
                                        None => {
                                            missing += 1;
                                            0.0
                                        }
                                    };
                                    if ci == 0 {
                                        first = v;
                                    }
                                    *slot = ((v * 32767.0) + 32768.0) as u16;
                                }
                                mono.push(first);
                            }
                            if missing > 0 {
                                queue_cb.record_underflow(missing);
                            }
                            let drained = popped && queue_cb.is_empty();
                            if popped {
                                playback_cb.notify_started();
                                echo_cb.push(&mono);
                                if drained {
                                    playback_cb.notify_drained();
                                }
                            }
                        },
                        err_fn,
                        None,
                    )
                }
                other => {
                    return Err(VoiceError::provider(
                        "audio",
                        format!("Nicht unterstuetztes Ausgabe-Sampleformat: {other:?}"),
                    ));
                }
            }
            .map_err(|e| VoiceError::provider("audio", format!("Ausgabestream nicht anlegbar: {e}")))?;
            stream
                .play()
                .map_err(|e| VoiceError::provider("audio", format!("Ausgabestream startet nicht: {e}")))?;
            let worker = {
                let feeder = echo_feeder.clone();
                let slot = echo_slot.clone();
                std::thread::Builder::new()
                    .name("echo-ref-feeder".to_string())
                    .spawn(move || echo_feeder_worker(feeder, slot, sample_rate))
                    .ok()
            };
            Ok(Self {
                device_name,
                sample_rate,
                channels,
                queue,
                echo_slot,
                echo_feeder,
                echo_worker: Mutex::new(worker),
                _stream: Mutex::new(Some(stream)),
                failed,
                last_error,
                error_count,
                diag_dropped,
                playback,
            })
        }
    }

    #[async_trait]
    impl AudioSink for CpalOutput {
        fn info(&self) -> OutputInfo {
            let (available, _) = resolve_device_name(&self.device_name, true);
            let failed = self.failed.load(Ordering::SeqCst);
            OutputInfo {
                backend: "cpal-wasapi".to_string(),
                device: self.device_name.clone(),
                live: available && !failed,
                mock: false,
            }
        }

        fn status(&self) -> serde_json::Value {
            let (available, _) = resolve_device_name(&self.device_name, true);
            let failed = self.failed.load(Ordering::SeqCst);
            let last_error = self.last_error.lock().unwrap().clone();
            serde_json::json!({
                "ok": available && !failed,
                "device": self.device_name,
                "available": available,
                "streamOk": !failed,
                "detail": if !available { Some("Ausgabegeraet nicht gefunden (abgezogen?)".to_string()) } else if failed { last_error.clone().or_else(|| Some("Audio-Stream-Fehler".to_string())) } else { None },
                "transientErrors": self.error_count.load(Ordering::Relaxed),
                "diagDropped": self.diag_dropped.load(Ordering::Relaxed),
                "queueCapacitySamples": self.queue.capacity(),
                "queueUnderflowSamples": self.queue.underflow_samples(),
                "queueOverflowSamples": self.queue.overflow_samples(),
                "queueClears": self.queue.clears(),
                "echoDroppedSamples": self.echo_feeder.dropped_samples(),
            })
        }

        fn realtime(&self) -> bool {
            true
        }

        fn attach_echo(&self, echo: Arc<EchoRuntime>) {
            if let Ok(mut slot) = self.echo_slot.lock() {
                *slot = Some(echo);
            }
        }

        fn feeds_echo_reference(&self) -> bool {
            self.echo_slot.lock().map(|s| s.is_some()).unwrap_or(false)
        }

        fn arm_playback(&self, tx: mpsc::UnboundedSender<PlaybackSignal>) -> u64 {
            self.playback.arm(tx)
        }

        fn disarm_playback(&self, token: u64) {
            self.playback.disarm(token);
        }

        fn take_playback_error(&self, token: u64) -> Option<&'static str> {
            self.playback.take_error(token)
        }

        async fn play_chunk(
            &self,
            pcm: Vec<f32>,
            sample_rate: u32,
            cancel: &CancellationToken,
        ) -> VoiceResult<PlaybackOutcome> {
            if cancel.is_cancelled() {
                return Ok(PlaybackOutcome::Cancelled);
            }
            if pcm.is_empty() {
                return Ok(PlaybackOutcome::Played);
            }
            let resampled = resample_linear(&pcm, sample_rate, self.sample_rate);
            // CA07-D6 (F4): bounded enqueue with async backpressure. The
            // cancellation re-check under the producer lock keeps the
            // CA07-D4B guarantee: an aborted turn leaves no late samples.
            let mut pushed = 0usize;
            while pushed < resampled.len() {
                if cancel.is_cancelled() {
                    self.stop();
                    return Ok(PlaybackOutcome::Cancelled);
                }
                let cancelled = {
                    let _guard = self.queue.producer_lock();
                    if cancel.is_cancelled() {
                        true
                    } else {
                        pushed += self.queue.push_locked(&resampled[pushed..], self.channels);
                        false
                    }
                };
                if cancelled {
                    self.stop();
                    return Ok(PlaybackOutcome::Cancelled);
                }
                if pushed < resampled.len() {
                    tokio::select! {
                        _ = cancel.cancelled() => {
                            self.stop();
                            return Ok(PlaybackOutcome::Cancelled);
                        }
                        _ = tokio::time::sleep(std::time::Duration::from_millis(4)) => {}
                    }
                }
            }
            let duration = resampled.len() as f64 / self.sample_rate as f64;
            let deadline =
                tokio::time::Instant::now() + std::time::Duration::from_secs_f64(duration + 2.0);
            loop {
                if cancel.is_cancelled() {
                    self.stop();
                    return Ok(PlaybackOutcome::Cancelled);
                }
                if self.queue.is_empty() {
                    return Ok(PlaybackOutcome::Played);
                }
                if tokio::time::Instant::now() >= deadline {
                    self.stop();
                    return Err(VoiceError::retryable(
                        "audio_output_timeout",
                        "Audioausgabe lief nicht leer",
                    ));
                }
                tokio::select! {
                    _ = cancel.cancelled() => {
                        self.stop();
                        return Ok(PlaybackOutcome::Cancelled);
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_millis(4)) => {}
                }
            }
        }

        fn stop(&self) {
            self.queue.clear();
            self.echo_feeder.clear();
        }

        // V05B: real frame streaming – enqueue frames without waiting for the
        // queue to drain, apply backpressure at 500 ms queued audio, and let
        // stop() drop every not-yet-played sample immediately.
        async fn push_stream(
            &self,
            pcm: Vec<f32>,
            sample_rate: u32,
            cancel: &CancellationToken,
        ) -> VoiceResult<PlaybackOutcome> {
            if cancel.is_cancelled() {
                self.stop();
                return Ok(PlaybackOutcome::Cancelled);
            }
            if pcm.is_empty() {
                return Ok(PlaybackOutcome::Played);
            }
            let max_queued_samples = (self.sample_rate as usize / 2).max(1) * self.channels;
            let resampled = resample_linear(&pcm, sample_rate, self.sample_rate);
            let mut pushed = 0usize;
            while pushed < resampled.len() {
                if cancel.is_cancelled() {
                    self.stop();
                    return Ok(PlaybackOutcome::Cancelled);
                }
                if self.queue.queued_samples() > max_queued_samples {
                    tokio::select! {
                        _ = cancel.cancelled() => {
                            self.stop();
                            return Ok(PlaybackOutcome::Cancelled);
                        }
                        _ = tokio::time::sleep(std::time::Duration::from_millis(4)) => {}
                    }
                    continue;
                }
                let cancelled = {
                    let _guard = self.queue.producer_lock();
                    // CA07-D4B: same cancel-under-lock guard as `play_chunk`.
                    if cancel.is_cancelled() {
                        true
                    } else {
                        pushed += self.queue.push_locked(&resampled[pushed..], self.channels);
                        false
                    }
                };
                if cancelled {
                    self.stop();
                    return Ok(PlaybackOutcome::Cancelled);
                }
                if pushed < resampled.len() {
                    tokio::select! {
                        _ = cancel.cancelled() => {
                            self.stop();
                            return Ok(PlaybackOutcome::Cancelled);
                        }
                        _ = tokio::time::sleep(std::time::Duration::from_millis(4)) => {}
                    }
                }
            }
            Ok(PlaybackOutcome::Played)
        }

        async fn end_stream(
            &self,
            _sample_rate: u32,
            cancel: &CancellationToken,
        ) -> VoiceResult<PlaybackOutcome> {
            // V06B fix: a single Qwen3-TTS segment can be several seconds long.
            // The old fixed 6 s deadline aborted any answer whose final queued
            // audio was longer than 6 s (audio_output_timeout). Scale the drain
            // deadline with the audio actually queued, plus a safety margin.
            let queued_frames = {
                let channels = self.channels.max(1);
                (self.queue.queued_samples() / channels) as f64
            };
            let queued_secs = queued_frames / self.sample_rate.max(1) as f64;
            let deadline = tokio::time::Instant::now()
                + std::time::Duration::from_secs_f64(queued_secs + 3.0);
            loop {
                if cancel.is_cancelled() {
                    self.stop();
                    return Ok(PlaybackOutcome::Cancelled);
                }
                if self.queue.is_empty() {
                    return Ok(PlaybackOutcome::Played);
                }
                if tokio::time::Instant::now() >= deadline {
                    self.stop();
                    return Err(VoiceError::retryable(
                        "audio_output_timeout",
                        "Audioausgabe lief nicht leer",
                    ));
                }
                tokio::select! {
                    _ = cancel.cancelled() => {
                        self.stop();
                        return Ok(PlaybackOutcome::Cancelled);
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_millis(4)) => {}
                }
            }
        }
    }

    pub fn build_input(input_device: &str) -> VoiceResult<Arc<dyn InputControl>> {
        Ok(Arc::new(CpalInput::new(input_device)))
    }

    pub fn build_output(output_device: &str) -> VoiceResult<Arc<dyn AudioSink>> {
        Ok(Arc::new(CpalOutput::new(output_device)?))
    }

    pub fn list() -> VoiceResult<serde_json::Value> {
        let host = cpal::default_host();
        let inputs: Vec<String> = host
            .input_devices()
            .map_err(|e| VoiceError::provider("audio", format!("Eingabegeraete nicht lesbar: {e}")))?
            .map(|d| d.to_string())
            .collect();
        let outputs: Vec<String> = host
            .output_devices()
            .map_err(|e| VoiceError::provider("audio", format!("Ausgabegeraete nicht lesbar: {e}")))?
            .map(|d| d.to_string())
            .collect();
        let (_, default_input) = resolve_device_name("", false);
        let (_, default_output) = resolve_device_name("", true);
        Ok(serde_json::json!({
            "backend": "cpal-wasapi",
            "inputs": inputs,
            "outputs": outputs,
            "defaultInput": default_input,
            "defaultOutput": default_output,
            "defaultPolicy": "INZONE H3 bevorzugt, sonst Windows-Standard"
        }))
    }
}

#[cfg(not(windows))]
mod platform_audio {
    use super::*;

    pub fn build_input(_input_device: &str) -> VoiceResult<Arc<dyn InputControl>> {
        Err(VoiceError::new(
            "audio_backend_unavailable",
            "CPAL/WASAPI ist nur im Windows-Build enthalten. In der Cloud: --input-wav verwenden oder --mock aktivieren.",
        ))
    }

    pub fn build_output(_output_device: &str) -> VoiceResult<Arc<dyn AudioSink>> {
        Err(VoiceError::new(
            "audio_backend_unavailable",
            "CPAL/WASAPI ist nur im Windows-Build enthalten. In der Cloud: --output-wav/--null-output verwenden oder --mock aktivieren.",
        ))
    }

    pub fn list() -> VoiceResult<serde_json::Value> {
        Err(VoiceError::new(
            "audio_backend_unavailable",
            "CPAL/WASAPI ist nur im Windows-Build enthalten.",
        ))
    }
}

#[cfg(test)]
mod d6_tests {
    use super::*;

    #[test]
    fn d6_f2_error_survives_sender_lock_contention_and_delivers_once() {
        let bridge = PlaybackBridge::default();
        let (tx, _rx) = mpsc::unbounded_channel::<PlaybackSignal>();
        let token = bridge.arm(tx);
        // Hold the sender mutex to simulate arm/disarm contention.
        let guard = bridge.tx.lock().unwrap();
        // Must not block on the held mutex (trying lock() here would deadlock).
        bridge.notify_error("audio_output_error");
        assert_eq!(bridge.error_count(), 1);
        // The lock-free state delivers the terminal error while the lock is held.
        assert_eq!(bridge.take_error(token), Some("audio_output_error"));
        // Exactly once.
        assert_eq!(bridge.take_error(token), None);
        drop(guard);
        bridge.disarm(token);
        assert_eq!(bridge.take_error(token), None);
    }

    #[test]
    fn d6_f2_error_contention_with_repeated_lock_cycles() {
        let bridge = Arc::new(PlaybackBridge::default());
        let (tx, _rx) = mpsc::unbounded_channel::<PlaybackSignal>();
        let token = bridge.arm(tx);
        let stop = Arc::new(AtomicBool::new(false));
        let contender = {
            let bridge = bridge.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                // Continuously exercise arm/disarm style locking while errors
                // are published from another thread.
                while !stop.load(Ordering::Relaxed) {
                    let guard = bridge.tx.lock().unwrap();
                    std::hint::spin_loop();
                    drop(guard);
                }
            })
        };
        for _ in 0..200 {
            bridge.notify_error("audio_output_error");
        }
        stop.store(true, Ordering::Relaxed);
        contender.join().unwrap();
        assert_eq!(bridge.error_count(), 200);
        assert_eq!(bridge.take_error(token), Some("audio_output_error"));
    }

    #[test]
    fn d6_f2_error_is_scoped_to_the_owning_turn_token() {
        let bridge = PlaybackBridge::default();
        let (tx1, _rx1) = mpsc::unbounded_channel::<PlaybackSignal>();
        let old_token = bridge.arm(tx1);
        bridge.notify_error("audio_output_error");
        // Preemption: a new turn arms the same sink before the old error is drained.
        let (tx2, mut rx2) = mpsc::unbounded_channel::<PlaybackSignal>();
        let new_token = bridge.arm(tx2);
        assert_ne!(old_token, new_token);
        assert_eq!(bridge.take_error(old_token), None, "old turn token is stale");
        assert_eq!(bridge.take_error(new_token), None, "new turn must not inherit old error");
        // Stale error notification after disarm is ignored entirely.
        bridge.disarm(new_token);
        bridge.notify_error("audio_output_error");
        assert_eq!(bridge.take_error(new_token), None);
        assert!(rx2.try_recv().is_err());
    }

    #[test]
    fn d6_f2_started_and_drained_count_dropped_channel_signals() {
        let bridge = PlaybackBridge::default();
        let (tx, mut rx) = mpsc::unbounded_channel::<PlaybackSignal>();
        let token = bridge.arm(tx);
        let guard = bridge.tx.lock().unwrap();
        bridge.notify_started();
        assert_eq!(bridge.dropped_started(), 1);
        drop(guard);
        bridge.notify_started();
        assert_eq!(rx.try_recv().ok(), Some(PlaybackSignal::Started));
        assert_eq!(bridge.dropped_started(), 1);
        let guard = bridge.tx.lock().unwrap();
        bridge.notify_drained();
        assert_eq!(bridge.dropped_drained(), 1);
        drop(guard);
        bridge.disarm(token);
    }

    #[test]
    fn d6_f4_sample_queue_saturation_underflow_and_clear() {
        let q = SampleQueue::new(8);
        // stereo: 8 samples capacity = 4 mono frames
        let pushed = q.try_push(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0], 2);
        assert_eq!(pushed, 4);
        assert_eq!(q.overflow_samples(), 4, "2 mono frames * 2 channels rejected");
        assert_eq!(q.queued_samples(), 8);
        assert!(!q.is_empty());
        let out: Vec<f32> = std::iter::from_fn(|| q.pop_sample()).collect();
        assert_eq!(out, vec![1.0, 1.0, 2.0, 2.0, 3.0, 3.0, 4.0, 4.0]);
        assert!(q.is_empty());
        // Underflow returns None and never blocks; the callback records silence.
        assert_eq!(q.pop_sample(), None);
        q.record_underflow(3);
        assert_eq!(q.underflow_samples(), 3);
        // Clear drops queued samples via the monotonic floor.
        assert_eq!(q.try_push(&[7.0, 8.0], 1), 2);
        q.clear();
        assert_eq!(q.clears(), 1);
        assert!(q.is_empty());
        assert_eq!(q.pop_sample(), None);
        // New samples after clear are delivered normally.
        assert_eq!(q.try_push(&[9.0], 1), 1);
        assert_eq!(q.pop_sample(), Some(9.0));
    }

    #[test]
    fn d6_f4_sample_queue_spsc_ordering_under_backpressure() {
        let q = Arc::new(SampleQueue::new(64));
        let cancel = CancellationToken::new();
        let producer = {
            let q = q.clone();
            std::thread::spawn(move || {
                let data: Vec<f32> = (0..10_000).map(|i| i as f32).collect();
                let mut pushed = 0usize;
                while pushed < data.len() {
                    let cancelled = {
                        let _guard = q.producer_lock();
                        if cancel.is_cancelled() {
                            true
                        } else {
                            pushed += q.push_locked(&data[pushed..], 1);
                            false
                        }
                    };
                    if cancelled {
                        break;
                    }
                    if pushed < data.len() {
                        std::thread::yield_now();
                    }
                }
                pushed
            })
        };
        let mut received: Vec<f32> = Vec::with_capacity(10_000);
        // Poll like an audio callback that runs slower than the producer.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while received.len() < 10_000 && std::time::Instant::now() < deadline {
            while let Some(v) = q.pop_sample() {
                received.push(v);
                if received.len() == 10_000 {
                    break;
                }
            }
            std::thread::yield_now();
        }
        let pushed = producer.join().unwrap();
        assert_eq!(pushed, 10_000);
        assert_eq!(received.len(), 10_000);
        assert!(received.iter().enumerate().all(|(i, v)| *v == i as f32));
        assert_eq!(q.overflow_samples(), 0);
        // Concurrent clear must never deliver cleared samples.
        let _ = q.try_push(&[42.0; 16], 1);
        q.clear();
        let mut drained = Vec::new();
        while let Some(v) = q.pop_sample() {
            drained.push(v);
        }
        assert!(drained.is_empty(), "cleared samples must not be played: {drained:?}");
    }

    #[test]
    fn d6_f4_echo_feeder_is_bounded_and_clearable() {
        let f = EchoFeeder::new(4);
        assert_eq!(f.push(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0]), 4);
        assert_eq!(f.dropped_samples(), 2);
        let mut out = Vec::new();
        assert_eq!(f.drain_into(&mut out, 16), 4);
        assert_eq!(out, vec![1.0, 2.0, 3.0, 4.0]);
        assert_eq!(f.drain_into(&mut out, 16), 0);
        f.push(&[7.0, 8.0]);
        f.clear();
        out.clear();
        assert_eq!(f.drain_into(&mut out, 16), 0);
        f.push(&[9.0]);
        out.clear();
        assert_eq!(f.drain_into(&mut out, 16), 1);
        assert_eq!(out, vec![9.0]);
    }
}

#[cfg(all(test, windows))]
mod d6_diag_tests {
    use super::platform_audio::{AudioDiagMsg, AudioDiagSink};
    use super::*;

    #[test]
    fn d6_f3_diag_queue_is_bounded_and_counts_drops() {
        let (tx, mut rx) = mpsc::channel::<AudioDiagMsg>(1);
        let dropped = Arc::new(AtomicU64::new(0));
        let pending = Arc::new(AtomicU64::new(0));
        let sink = AudioDiagSink::with_sender(tx, dropped.clone(), pending.clone());
        let device: Arc<str> = Arc::from("synthetic-device");
        let last_error = Arc::new(Mutex::new(None));
        let err = |code| cpal::Error::with_message(cpal::ErrorKind::DeviceNotAvailable, code);
        // Capacity 1: first send fills the channel, the second is dropped and
        // counted without waiting, the third reports the drop.
        sink.send_error(true, &device, err("e1"), 1, last_error.clone());
        sink.send_error(true, &device, err("e2"), 2, last_error.clone());
        assert_eq!(dropped.load(Ordering::Relaxed), 1, "overflow is counted");
        let first = rx.try_recv().expect("first message queued");
        assert_eq!(first.dropped, 0);
        sink.send_error(true, &device, err("e3"), 3, last_error.clone());
        let third = rx.try_recv().expect("third message queued");
        assert_eq!(third.dropped, 1, "dropped diagnostics are reported");
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
    }
}
