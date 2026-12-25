//! V06B-HF04 runtime regression tests RT-02..RT-11.
//!
//! These tests are offline/synthetic: no microphone, speaker, GPU, STT/TTS
//! model or live Ollama runner is used. They cover the engine-side parts of
//! RT-02..RT-11; the physical acoustic loopback measurements and real Ollama
//! runner recovery stay pending until Robin explicitly releases the live phase.

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use ferrum_voice::audio::resample_linear;
use ferrum_voice::audio_io::{
    AudioSink, InputControl, ManualInput, NullSink, OutputInfo, PlaybackOutcome,
};
use ferrum_voice::config::EngineConfig;
use ferrum_voice::engine::{
    spawn_engine, EngineDeps, EngineHandle, EngineStatus, TurnMetrics, VoiceEvent, VoiceState,
};
use ferrum_voice::error::{VoiceError, VoiceResult};
use ferrum_voice::providers::brain_http::OllamaBrainAdapter;
use ferrum_voice::providers::mock::MockTts;
use ferrum_voice::providers::{
    BrainAdapter, BrainChunk, BrainRequest, ProviderInfo, SttProvider, SttResult, TtsAudio,
    TtsProvider, TtsRequest, TtsStreamItem,
};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::f32::consts::PI;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

fn base_config() -> EngineConfig {
    let mut cfg = EngineConfig::default();
    cfg.voice.interrupted_hold_ms = 120;
    cfg.voice.barge_guard_ms = 0;
    cfg.voice.wake_followup_ms = 2_000;
    cfg.voice.hands_free = true;
    cfg.voice.wake_word = false;
    cfg.voice.barge_in = true;
    cfg.voice.barge_in_vad = true;
    cfg.voice.echo_mode = "headset".to_string();
    cfg.voice.echo_guard_db = -30.0;
    cfg.voice.echo_residual_margin_db = 0.0;
    cfg.voice.echo_cancellation = true;
    cfg.voice.post_speech_guard_ms = 0;
    cfg.vad.barge_in_min_ms = 180;
    cfg.vad.barge_gap_ms = 150;
    cfg.vad.barge_window_ms = 350;
    cfg.vad.barge_endpoint_ms = 600;
    cfg.vad.speech_end_ms = 900;
    cfg.vad.pause_ms = 300;
    cfg.vad.adaptive_endpoint = true;
    cfg.vad.end_extension_ms = 650;
    cfg.vad.max_end_ms = 2_200;
    cfg.tts.min_chunk_chars = 8;
    cfg.brain.provider = "mock".to_string();
    cfg.stt.provider = "mock".to_string();
    cfg.tts.provider = "mock".to_string();
    cfg
}

fn tone_frame(amp: f32) -> Vec<f32> {
    (0..480)
        .map(|i| (2.0 * PI * 220.0 * i as f32 / 16_000.0).sin() * amp)
        .collect()
}

fn continuous_tone_frame(idx: usize, amp: f32) -> Vec<f32> {
    (0..480)
        .map(|i| {
            let n = (idx * 480 + i) as f32;
            let t = n / 16_000.0;
            let carrier = (2.0 * PI * 330.0 * t).sin()
                + 0.35 * (2.0 * PI * 660.0 * t).sin()
                + 0.15 * (2.0 * PI * 990.0 * t).sin();
            let envelope = 0.75 + 0.25 * (2.0 * PI * 4.0 * t).sin();
            carrier * envelope * amp
        })
        .collect()
}

fn silence_frames(n: usize) -> Vec<Vec<f32>> {
    vec![vec![0.0; 480]; n]
}

fn frame_rms(frame: &[f32]) -> f32 {
    let sum_sq: f64 = frame.iter().map(|s| (*s as f64) * (*s as f64)).sum();
    (sum_sq / frame.len().max(1) as f64).sqrt() as f32
}

fn echo_frame_fn<'a>(echo_full: &'a [f32], pos: &'a mut usize) -> impl FnMut() -> Vec<f32> + 'a {
    move || {
        let mut frame = vec![0.0_f32; 480];
        if *pos < echo_full.len() {
            let end = (*pos + 480).min(echo_full.len());
            for (i, s) in echo_full[*pos..end].iter().enumerate() {
                frame[i] = *s;
            }
            *pos = end;
        }
        frame
    }
}

async fn send_frames(handle: &EngineHandle, frames: Vec<Vec<f32>>) {
    for frame in frames {
        handle.audio_tx().send(frame).await.expect("audio channel closed");
    }
}

async fn wait_status<F: Fn(&EngineStatus) -> bool>(
    handle: &EngineHandle,
    timeout: Duration,
    predicate: F,
) -> EngineStatus {
    let deadline = Instant::now() + timeout;
    loop {
        let status = handle.status();
        if predicate(&status) {
            return status;
        }
        if Instant::now() >= deadline {
            panic!("Timeout beim Warten auf Status: {status:#?}");
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn wait_capturing(handle: &EngineHandle) {
    wait_status(handle, Duration::from_secs(1), |s| s.capturing).await;
}

struct RecordingStt {
    buffers: Arc<Mutex<Vec<Vec<f32>>>>,
    replies: Mutex<VecDeque<String>>,
    latency_ms: f64,
    calls: Arc<AtomicUsize>,
}

impl RecordingStt {
    fn new(buffers: Arc<Mutex<Vec<Vec<f32>>>>, replies: &[&str], latency_ms: f64) -> Self {
        Self {
            buffers,
            replies: Mutex::new(replies.iter().map(|s| s.to_string()).collect()),
            latency_ms,
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }

}

#[async_trait]
impl SttProvider for RecordingStt {
    fn info(&self) -> ProviderInfo {
        ProviderInfo::mock("stt", "recording-hf04-rt")
    }

    async fn transcribe(&self, audio: &[f32], sample_rate: u32, _language: &str) -> VoiceResult<SttResult> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.buffers.lock().unwrap().push(audio.to_vec());
        let text = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| "Stopp".to_string());
        Ok(SttResult {
            text,
            provider: self.info(),
            latency_ms: self.latency_ms,
            audio_ms: if sample_rate > 0 {
                audio.len() as f64 * 1000.0 / sample_rate as f64
            } else {
                0.0
            },
        })
    }
}

struct ScriptedBrain {
    text: String,
    calls: Arc<AtomicUsize>,
}

impl ScriptedBrain {
    fn new(text: &str) -> (Self, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Self {
                text: text.to_string(),
                calls: calls.clone(),
            },
            calls,
        )
    }
}

#[async_trait]
impl BrainAdapter for ScriptedBrain {
    fn info(&self) -> ProviderInfo {
        ProviderInfo::mock("brain", "scripted-hf04-rt")
    }

    async fn respond(&self, _request: BrainRequest, tx: mpsc::Sender<BrainChunk>) -> VoiceResult<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let _ = tx.send(BrainChunk::Delta(self.text.clone())).await;
        let _ = tx.send(BrainChunk::Done { meta: None }).await;
        Ok(())
    }
}

/// Captures playback PCM handed to the sink so tests can synthesize an echo path.
struct EchoRecordingSink {
    inner: NullSink,
    recorded: Arc<Mutex<Vec<f32>>>,
    sample_rate: Arc<AtomicU32>,
}

#[async_trait]
impl AudioSink for EchoRecordingSink {
    fn info(&self) -> OutputInfo {
        self.inner.info()
    }

    fn realtime(&self) -> bool {
        true
    }

    async fn play_chunk(
        &self,
        pcm: Vec<f32>,
        sample_rate: u32,
        cancel: &CancellationToken,
    ) -> VoiceResult<PlaybackOutcome> {
        self.sample_rate.store(sample_rate, Ordering::SeqCst);
        self.recorded.lock().unwrap().extend_from_slice(&pcm);
        self.inner.play_chunk(pcm, sample_rate, cancel).await
    }

    fn stop(&self) {
        self.inner.stop();
    }
}

fn streaming_tts(
    chunks: usize,
    chunk_ms: usize,
    delay_ms: u64,
    chunk_sleep_ms: u64,
) -> (Arc<StreamingToneTts>, Arc<AtomicUsize>, Arc<AtomicBool>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let cancelled = Arc::new(AtomicBool::new(false));
    (
        Arc::new(StreamingToneTts {
            chunks,
            chunk_ms,
            delay_ms,
            chunk_sleep_ms,
            calls: calls.clone(),
            cancelled: cancelled.clone(),
            info: ProviderInfo::mock("tts", "streaming-tone-rt"),
        }),
        calls,
        cancelled,
    )
}

struct StreamingToneTts {
    chunks: usize,
    chunk_ms: usize,
    delay_ms: u64,
    chunk_sleep_ms: u64,
    calls: Arc<AtomicUsize>,
    cancelled: Arc<AtomicBool>,
    info: ProviderInfo,
}

#[async_trait]
impl TtsProvider for StreamingToneTts {
    fn info(&self) -> ProviderInfo {
        self.info.clone()
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    async fn synthesize(&self, _text: &str, _speed: f32) -> VoiceResult<TtsAudio> {
        Err(VoiceError::provider("tts", "streaming-only test provider"))
    }

    async fn synthesize_stream(
        &self,
        _req: TtsRequest,
        tx: mpsc::Sender<TtsStreamItem>,
        cancel: &CancellationToken,
    ) -> VoiceResult<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let sr = 16_000_u32;
        if tx
            .send(TtsStreamItem::Start {
                sample_rate: sr,
                provider: self.info.clone(),
                voice: Some("test".to_string()),
            })
            .await
            .is_err()
        {
            return Ok(());
        }
        if self.delay_ms > 0 {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => { self.cancelled.store(true, Ordering::SeqCst); return Ok(()); }
                _ = tokio::time::sleep(Duration::from_millis(self.delay_ms)) => {}
            }
        }
        let samples_per_chunk = (sr as usize * self.chunk_ms / 1000).max(1);
        for i in 0..self.chunks {
            if cancel.is_cancelled() {
                self.cancelled.store(true, Ordering::SeqCst);
                return Ok(());
            }
            let samples: Vec<f32> = (0..samples_per_chunk)
                .map(|j| {
                    let n = i * samples_per_chunk + j;
                    let t = n as f32 / sr as f32;
                    (2.0 * PI * 240.0 * t).sin() * 0.25
                })
                .collect();
            if tx
                .send(TtsStreamItem::Audio { samples })
                .await
                .is_err()
            {
                return Ok(());
            }
            if self.chunk_sleep_ms > 0 {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => { self.cancelled.store(true, Ordering::SeqCst); return Ok(()); }
                    _ = tokio::time::sleep(Duration::from_millis(self.chunk_sleep_ms)) => {}
                }
            }
        }
        let total_ms = (self.chunks * self.chunk_ms) as f64;
        let _ = tx
            .send(TtsStreamItem::Done {
                provider: self.info.clone(),
                first_frame_ms: self.delay_ms as f64,
                total_ms: (self.delay_ms as f64) + total_ms,
                duration_ms: total_ms,
                chunks: self.chunks as u32,
                cancelled: false,
            })
            .await;
        Ok(())
    }
}

struct QueueTrackingSink {
    queue: Mutex<VecDeque<f32>>,
    stopped: AtomicBool,
    stop_calls: AtomicUsize,
    cleared_samples: AtomicUsize,
    chunks_after_stop: AtomicUsize,
    max_queue: AtomicUsize,
}

impl QueueTrackingSink {
    fn new() -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            stopped: AtomicBool::new(false),
            stop_calls: AtomicUsize::new(0),
            cleared_samples: AtomicUsize::new(0),
            chunks_after_stop: AtomicUsize::new(0),
            max_queue: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl AudioSink for QueueTrackingSink {
    fn info(&self) -> OutputInfo {
        OutputInfo {
            backend: "queue-test".to_string(),
            device: "queue-test".to_string(),
            live: false,
            mock: true,
        }
    }

    fn realtime(&self) -> bool {
        false
    }

    async fn play_chunk(
        &self,
        pcm: Vec<f32>,
        _sample_rate: u32,
        cancel: &CancellationToken,
    ) -> VoiceResult<PlaybackOutcome> {
        self.push_stream(pcm, _sample_rate, cancel).await
    }

    fn stop(&self) {
        self.stop_calls.fetch_add(1, Ordering::SeqCst);
        let mut q = self.queue.lock().unwrap();
        let n = q.len();
        if !self.stopped.swap(true, Ordering::SeqCst) {
            self.cleared_samples.fetch_add(n, Ordering::SeqCst);
            q.clear();
        }
    }

    async fn begin_stream(&self, _sample_rate: u32, _cancel: &CancellationToken) -> VoiceResult<()> {
        self.queue.lock().unwrap().clear();
        self.stopped.store(false, Ordering::SeqCst);
        Ok(())
    }

    async fn push_stream(
        &self,
        pcm: Vec<f32>,
        _sample_rate: u32,
        cancel: &CancellationToken,
    ) -> VoiceResult<PlaybackOutcome> {
        if self.stopped.load(Ordering::SeqCst) {
            self.chunks_after_stop.fetch_add(1, Ordering::SeqCst);
            return Ok(PlaybackOutcome::Cancelled);
        }
        if cancel.is_cancelled() {
            return Ok(PlaybackOutcome::Cancelled);
        }
        {
            let mut q = self.queue.lock().unwrap();
            q.extend(pcm.iter().copied());
            let len = q.len();
            let prev = self.max_queue.load(Ordering::SeqCst);
            if len > prev {
                self.max_queue.store(len, Ordering::SeqCst);
            }
        }
        // Real-time pacing: chunks are 30 ms; the streaming turn must still be
        // active when the barge-in arrives.
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Ok(PlaybackOutcome::Cancelled),
            _ = tokio::time::sleep(Duration::from_millis(30)) => Ok(PlaybackOutcome::Played),
        }
    }

    async fn end_stream(&self, _sample_rate: u32, cancel: &CancellationToken) -> VoiceResult<PlaybackOutcome> {
        if cancel.is_cancelled() || self.stopped.load(Ordering::SeqCst) {
            Ok(PlaybackOutcome::Cancelled)
        } else {
            Ok(PlaybackOutcome::Played)
        }
    }
}

struct DropFlag(Arc<AtomicBool>);
impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

struct HangingBrain {
    started: Arc<AtomicBool>,
    dropped: Arc<AtomicBool>,
    calls: Arc<AtomicUsize>,
}

impl HangingBrain {
    fn new() -> (Self, Arc<AtomicBool>, Arc<AtomicBool>, Arc<AtomicUsize>) {
        let started = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Self {
                started: started.clone(),
                dropped: dropped.clone(),
                calls: calls.clone(),
            },
            started,
            dropped,
            calls,
        )
    }
}

#[async_trait]
impl BrainAdapter for HangingBrain {
    fn info(&self) -> ProviderInfo {
        ProviderInfo::mock("brain", "hanging-hf04-rt")
    }

    async fn respond(&self, _request: BrainRequest, tx: mpsc::Sender<BrainChunk>) -> VoiceResult<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let _guard = DropFlag(self.dropped.clone());
        self.started.store(true, Ordering::SeqCst);
        let _ = tx.closed().await;
        Ok(())
    }
}

struct LongToneTts {
    ms: u64,
    calls: Arc<AtomicUsize>,
    info: ProviderInfo,
}

#[async_trait]
impl TtsProvider for LongToneTts {
    fn info(&self) -> ProviderInfo {
        self.info.clone()
    }

    async fn synthesize(&self, _text: &str, _speed: f32) -> VoiceResult<TtsAudio> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let sr = 16_000_u32;
        let n = (sr as u64 * self.ms / 1000) as usize;
        let samples: Vec<f32> = (0..n)
            .map(|i| {
                let t = i as f32 / sr as f32;
                let envelope = 0.7 + 0.3 * (2.0 * PI * 3.5 * t).sin();
                ((2.0 * PI * 210.0 * t).sin() * 0.5
                    + (2.0 * PI * 420.0 * t).sin() * 0.2
                    + (2.0 * PI * 630.0 * t).sin() * 0.1)
                    * envelope
                    * 0.35
            })
            .collect();
        Ok(TtsAudio {
            samples,
            sample_rate: sr,
            provider: self.info.clone(),
            latency_ms: 0.0,
            duration_ms: self.ms as f64,
        })
    }
}

fn spawn_mock_echo_engine_with_replies(
    cfg: EngineConfig,
    replies: &[&str],
    latency_ms: f64,
    brain_text: &str,
) -> (
    EngineHandle,
    Arc<Mutex<Vec<Vec<f32>>>>,
    Arc<Mutex<Vec<f32>>>,
    Arc<AtomicU32>,
    broadcast::Receiver<VoiceEvent>,
    Arc<AtomicUsize>,
) {
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let input_trait: Arc<dyn InputControl> = input.clone();
    let recorded = Arc::new(Mutex::new(Vec::<f32>::new()));
    let sample_rate = Arc::new(AtomicU32::new(0));
    let sink: Arc<dyn AudioSink> = Arc::new(EchoRecordingSink {
        inner: NullSink::new(true),
        recorded: recorded.clone(),
        sample_rate: sample_rate.clone(),
    });
    let stt_buffers = Arc::new(Mutex::new(Vec::<Vec<f32>>::new()));
    let (brain, calls) = ScriptedBrain::new(brain_text);
    let handle = spawn_engine(
        cfg,
        EngineDeps {
            stt: Arc::new(RecordingStt::new(stt_buffers.clone(), replies, latency_ms)),
            tts: Arc::new(MockTts::new(45.0)),
            brain: Arc::new(brain),
            sink,
            input: input_trait,
            wake: None,
            voice_id: None,
        },
    );
    let rx = handle.subscribe();
    (handle, stt_buffers, recorded, sample_rate, rx, calls)
}

/// RT-02 (offline synthetic part): 20 natural short reference double-talk
/// trials in speaker mode with AEC3, echo_residual_margin_db=0.0 and
/// echo_guard_db=-30.0 (unchanged thresholds). The real acoustic loopback
/// acceptance remains pending until the live phase.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rt_02_speaker_reference_double_talk_20_trials() {
    let mut cfg = base_config();
    cfg.voice.echo_mode = "speaker".to_string();
    cfg.voice.echo_guard_db = -30.0;
    cfg.voice.echo_cancellation = true;
    cfg.voice.echo_residual_margin_db = 0.0;
    cfg.vad.speech_end_ms = 300;
    cfg.vad.pause_ms = 250;
    cfg.vad.adaptive_endpoint = false;
    let long_answer = "Dies ist eine lange Antwort fuer den HF04 Speaker-Double-Talk Regressionstest. Sie enthaelt mehrere Saetze und bleibt waehrend der natuerlichen kurzen Unterbrechung aktiv. Bitte nicht durch die eigene Stimme unterbrechen. Der Echo Pfad wird mit AEC3 geprueft und die Antwort laeuft weiter bis der Nutzer spricht.";
    let commands = ["Stopp", "Warte mal", "Moment mal"];
    let mut replies: Vec<String> = Vec::new();
    for i in 0..20 {
        replies.push("Status bitte".to_string());
        replies.push(commands[i % commands.len()].to_string());
    }
    let reply_refs: Vec<&str> = replies.iter().map(|s| s.as_str()).collect();
    let (handle, _buffers, recorded, sample_rate, mut rx, _calls) =
        spawn_mock_echo_engine_with_replies(cfg, &reply_refs, 0.0, long_answer);
    wait_capturing(&handle).await;

    let mut accepted = 0usize;
    for trial in 0..20usize {
        wait_status(&handle, Duration::from_secs(2), |s| {
            matches!(s.state, VoiceState::Idle | VoiceState::FollowUp | VoiceState::Listening | VoiceState::Gaming)
        })
        .await;
        let recorded_start = recorded.lock().unwrap().len();
        // Start a hands-free turn (MockTts segment is recorded once playback starts).
        send_frames(&handle, vec![tone_frame(0.35); 10]).await;
        send_frames(&handle, silence_frames(12)).await;
        let speaking = wait_status(&handle, Duration::from_secs(4), |s| s.state == VoiceState::Speaking).await;
        assert_eq!(speaking.state, VoiceState::Speaking);
        tokio::time::sleep(Duration::from_millis(35)).await;
        let sr = sample_rate.load(Ordering::SeqCst).max(1);
        let new_playback = {
            let guard = recorded.lock().unwrap();
            guard[recorded_start.min(guard.len())..].to_vec()
        };
        assert!(!new_playback.is_empty(), "trial {trial}: keine TTS-Ausgabe aufgezeichnet");
        let echo_full = resample_linear(&new_playback, sr, 16_000);
        let gain = 10.0_f32.powf(-12.0 / 20.0);
        // Short echo-only convergence window on the active reference.
        let mut pos = 0usize;
        for _ in 0..18 {
            let mut frame = echo_frame_fn(&echo_full, &mut pos)();
            for sample in frame.iter_mut() {
                *sample *= gain;
            }
            handle.audio_tx().send(frame).await.unwrap();
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(handle.status().state, VoiceState::Speaking, "trial {trial}: Echo allein unterbrach");

        let mut detected = false;
        for idx in 0..24usize {
            let mut echo = echo_frame_fn(&echo_full, &mut pos)();
            for sample in echo.iter_mut() {
                *sample *= gain;
            }
            let user = continuous_tone_frame(idx, 0.35);
            let mixed: Vec<f32> = echo.iter().zip(user.iter()).map(|(e, u)| e + u).collect();
            handle.audio_tx().send(mixed).await.unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;
            while let Ok(ev) = rx.try_recv() {
                if ev.kind == "voice.barge_in" && ev.data["phase"] == "detected" {
                    detected = true;
                }
            }
            if detected {
                break;
            }
        }
        assert!(detected, "trial {trial}: natuerliche Unterbrechung im Speaker-Modus nicht akzeptiert");
        accepted += 1;
        // Finish the interrupting word and send the 600-ms barge endpoint.
        for idx in 0..4usize {
            handle
                .audio_tx()
                .send(continuous_tone_frame(40 + idx, 0.35))
                .await
                .unwrap();
        }
        for _ in 0..21 {
            handle.audio_tx().send(vec![0.0; 480]).await.unwrap();
            tokio::time::sleep(Duration::from_millis(8)).await;
        }
        let after = wait_status(&handle, Duration::from_secs(2), |s| {
            s.recent_metrics.last().map(|m| m.outcome == "stopped").unwrap_or(false)
        })
        .await;
        assert_eq!(after.recent_metrics.last().unwrap().outcome, "stopped", "trial {trial}");
    }
    let final_status = handle.refresh_status().await;
    assert_eq!(accepted, 20);
    assert!(final_status.echo.accepted_barge_ins >= 20);
    assert_eq!(final_status.settings.echo_mode, "speaker");
    assert!(final_status.settings.echo_cancellation);
    assert_eq!(final_status.settings.echo_residual_margin_db, 0.0);
    handle.shutdown().await;
}

/// RT-03 (offline part): after an accepted barge-in the streaming queue is
/// cleared by sink.stop(), no chunk is accepted after stop, and no further
/// output frames of the cancelled turn are emitted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rt_03_audio_queue_and_backend_abort_clears_playback() {
    let mut cfg = base_config();
    // Isolate queue/abort behaviour from the echo path (protected separately
    // by RT-02/RT-11 with the real speaker AEC configuration).
    cfg.voice.echo_mode = "off".to_string();
    cfg.vad.adaptive_endpoint = false;
    cfg.vad.speech_end_ms = 300;
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let input_trait: Arc<dyn InputControl> = input.clone();
    let sink_impl = Arc::new(QueueTrackingSink::new());
    let sink_trait: Arc<dyn AudioSink> = sink_impl.clone();
    let stt_buffers = Arc::new(Mutex::new(Vec::<Vec<f32>>::new()));
    let (tts, tts_calls, _tts_cancelled) = streaming_tts(120, 30, 0, 6);
    let (brain, _brain_calls) = ScriptedBrain::new("Hallo. Dies ist eine laengere gestreamte Antwort.");
    let handle = spawn_engine(
        cfg,
        EngineDeps {
            stt: Arc::new(RecordingStt::new(stt_buffers, &["Status bitte", "Stopp"], 0.0)),
            tts,
            brain: Arc::new(brain),
            sink: sink_trait,
            input: input_trait,
            wake: None,
            voice_id: None,
        },
    );
    let mut rx = handle.subscribe();
    wait_capturing(&handle).await;
    send_frames(&handle, vec![tone_frame(0.35); 10]).await;
    send_frames(&handle, silence_frames(12)).await;
    wait_status(&handle, Duration::from_secs(3), |s| s.state == VoiceState::Speaking).await;
    // Wait until the streaming queue has actually buffered samples.
    let deadline = Instant::now() + Duration::from_secs(2);
    while sink_impl.max_queue.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline, "Queue wurde nicht befuellt");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(tts_calls.load(Ordering::SeqCst) >= 1);
    let before_stop = sink_impl.queue.lock().unwrap().len();
    assert!(before_stop > 0, "Queue muss vor stop() nicht leer sein");
    // Drop pre-barge output events so only post-cancel frames are counted.
    while rx.try_recv().is_ok() {}

    for _ in 0..12 {
        handle.audio_tx().send(tone_frame(0.35)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        while rx.try_recv().is_ok() {}
    }
    let cancelled = wait_status(&handle, Duration::from_secs(2), |s| {
        s.recent_metrics.iter().any(|m| m.outcome == "cancelled" && m.error.as_deref() == Some("barge_in"))
    })
    .await;
    let cancelled_id = cancelled
        .recent_metrics
        .iter()
        .find(|m| m.outcome == "cancelled")
        .map(|m| m.turn_id.clone())
        .unwrap();
    // Collect a short event window after the cancel.
    let mut late_output_frames = 0usize;
    let deadline = Instant::now() + Duration::from_millis(300);
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(20), rx.recv()).await {
            Ok(Ok(ev)) => {
                if ev.kind == "voice.audio"
                    && ev.data["source"] == "tts-output"
                    && ev.data["turn_id"].as_str() == Some(cancelled_id.as_str())
                {
                    late_output_frames += 1;
                }
            }
            _ => {}
        }
    }
    assert!(sink_impl.stop_calls.load(Ordering::SeqCst) >= 1, "sink.stop() wurde nicht aufgerufen");
    assert!(sink_impl.cleared_samples.load(Ordering::SeqCst) > 0, "Queue war bei stop() leer");
    assert!(sink_impl.queue.lock().unwrap().is_empty(), "Engine-Queue nach stop() nicht leer");
    assert_eq!(
        sink_impl.chunks_after_stop.load(Ordering::SeqCst),
        0,
        "Streaming-Chunk wurde nach stop() angenommen"
    );
    assert_eq!(late_output_frames, 0, "Ausgabe-Frames des abgebrochenen Turns nach Cancel");
    let status = handle.refresh_status().await;
    assert_ne!(status.state, VoiceState::Speaking);
    handle.shutdown().await;
}

/// RT-04 (offline part): interrupting phrase with a 210-ms internal gap
/// (>150 ms tolerance, <=300 ms) is kept from its onset to STT, reaches the
/// stop phrase path and starts neither brain nor TTS for the interrupting turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rt_04_gap_phrase_preserved_from_onset() {
    let mut cfg = base_config();
    // Active reference with AEC3 in headset mode (raw double-talk fallback
    // available). Speaker-mode live behaviour is part of the acoustic phase.
    cfg.voice.echo_mode = "headset".to_string();
    cfg.vad.adaptive_endpoint = false;
    cfg.vad.speech_end_ms = 300;
    cfg.vad.pause_ms = 250;
    let long_answer = "Dies ist eine lange Antwort fuer den HF04 Phrasen-Regressionstest. Sie enthaelt mehrere Saetze und bleibt waehrend der Unterbrechung aktiv. Der komplette kurze Befehl muss im STT-Puffer erhalten bleiben.";
    let (handle, stt_buffers, recorded, sample_rate, mut rx, brain_calls) =
        spawn_mock_echo_engine_with_replies(cfg, &["Status bitte", "Warte mal"], 0.0, long_answer);
    wait_capturing(&handle).await;
    send_frames(&handle, vec![tone_frame(0.35); 12]).await;
    send_frames(&handle, silence_frames(18)).await;
    wait_status(&handle, Duration::from_secs(3), |s| s.state == VoiceState::Speaking).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let sr = sample_rate.load(Ordering::SeqCst).max(1);
    let playback = recorded.lock().unwrap().clone();
    assert!(!playback.is_empty());
    let echo_full = resample_linear(&playback, sr, 16_000);
    let gain = 10.0_f32.powf(-12.0 / 20.0);
    for _ in 0..2 {
        handle.audio_tx().send(vec![0.0; 480]).await.unwrap();
    }
    let mut pos = 0usize;
    for _ in 0..40 {
        let mut frame = echo_frame_fn(&echo_full, &mut pos)();
        for sample in frame.iter_mut() {
            *sample *= gain;
        }
        handle.audio_tx().send(frame).await.unwrap();
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(handle.status().state, VoiceState::Speaking, "Echo allein unterbrach");

    // 5 speech frames (150 ms), 7 gap frames (210 ms > 150 ms), then long
    // enough continuation speech for fresh 180-ms evidence after the gap.
    let mut detected = false;
    let mut frame_idx = 0usize;
    for part in 0..22usize {
        let speech = !(5..12).contains(&part);
        let mut echo = echo_frame_fn(&echo_full, &mut pos)();
        for sample in echo.iter_mut() {
            *sample *= gain;
        }
        let mixed = if speech {
            let user = continuous_tone_frame(frame_idx, 0.35);
            frame_idx += 1;
            echo.iter().zip(user.iter()).map(|(e, u)| e + u).collect()
        } else {
            echo
        };
        handle.audio_tx().send(mixed).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        while let Ok(ev) = rx.try_recv() {
            if ev.kind == "voice.barge_in" && ev.data["phase"] == "detected" {
                detected = true;
            }
        }
        if detected {
            break;
        }
    }
    assert!(detected, "Barge-in mit 210-ms-Binnenluecke wurde nicht akzeptiert");
    for idx in 0..4usize {
        handle
            .audio_tx()
            .send(continuous_tone_frame(100 + idx, 0.35))
            .await
            .unwrap();
    }
    for _ in 0..21 {
        handle.audio_tx().send(vec![0.0; 480]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(8)).await;
    }
    let after = wait_status(&handle, Duration::from_secs(2), |s| {
        s.recent_metrics.last().map(|m| m.outcome == "stopped").unwrap_or(false)
    })
    .await;
    assert_eq!(after.recent_metrics.last().unwrap().outcome, "stopped");
    assert_eq!(brain_calls.load(Ordering::SeqCst), 1, "Barge-Stopp darf kein Brain starten");
    let buffers = stt_buffers.lock().unwrap();
    assert!(buffers.len() >= 2, "Barge-Turn hat STT nicht erreicht");
    let speech = &buffers[1];
    let duration_ms = speech.len() as f64 * 1000.0 / 16_000.0;
    assert!(
        duration_ms >= 850.0 && duration_ms <= 1900.0,
        "Barge-Pufferlaenge unerwartet: {duration_ms:.1} ms (vollstaendige Phrase + Endpunkt erwartet)"
    );
    let frames: Vec<&[f32]> = speech.chunks(480).collect();
    // The STT buffer must contain the pre-gap onset run AND the post-gap
    // continuation run (two active runs separated by the 210-ms gap).
    let active: Vec<bool> = frames.iter().map(|f| frame_rms(f) > 0.004).collect();
    let first_active = active.iter().position(|a| *a);
    let mut pre_gap_active = 0usize;
    let mut gap_frames = 0usize;
    let mut post_gap_active = 0usize;
    if let Some(start) = first_active {
        let mut i = start;
        while i < active.len() && active[i] {
            pre_gap_active += 1;
            i += 1;
        }
        while i < active.len() && !active[i] {
            gap_frames += 1;
            i += 1;
        }
        while i < active.len() && active[i] {
            post_gap_active += 1;
            i += 1;
        }
    }
    assert!(
        pre_gap_active >= 5 && gap_frames >= 6 && post_gap_active >= 4,
        "Phrasenbeginn vor der 210-ms-Luecke fehlt im STT-Puffer (vor Luecke {pre_gap_active} aktiv, Luecke {gap_frames} Frames, danach {post_gap_active} aktiv)"
    );
    handle.shutdown().await;
}

/// RT-06: a barge-in cancel keeps the live partial metrics of the turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rt_06_partial_metrics_preserved_on_barge_cancel() {
    let mut cfg = base_config();
    cfg.voice.echo_mode = "headset".to_string();
    cfg.vad.adaptive_endpoint = false;
    cfg.vad.speech_end_ms = 300;
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let input_trait: Arc<dyn InputControl> = input.clone();
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(true));
    let stt_buffers = Arc::new(Mutex::new(Vec::<Vec<f32>>::new()));
    let (brain, _calls) = ScriptedBrain::new(
        "Dies ist eine lange Antwort fuer den HF04 Partial-Metriken-Test. Sie enthaelt mehrere Saetze und bleibt waehrend der Unterbrechung in der Wiedergabe. Die Teilmetriken muessen beim Abbruch erhalten bleiben.",
    );
    let handle = spawn_engine(
        cfg,
        EngineDeps {
            stt: Arc::new(RecordingStt::new(stt_buffers, &["Status bitte", "Stopp"], 12.5)),
            tts: Arc::new(MockTts::new(45.0)),
            brain: Arc::new(brain),
            sink,
            input: input_trait,
            wake: None,
            voice_id: None,
        },
    );
    wait_capturing(&handle).await;
    send_frames(&handle, vec![tone_frame(0.35); 10]).await;
    send_frames(&handle, silence_frames(12)).await;
    wait_status(&handle, Duration::from_secs(3), |s| s.state == VoiceState::Speaking).await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    for _ in 0..12 {
        handle.audio_tx().send(tone_frame(0.35)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let status = wait_status(&handle, Duration::from_secs(2), |s| {
        s.recent_metrics.iter().any(|m| m.outcome == "cancelled")
    })
    .await;
    let m: &TurnMetrics = status
        .recent_metrics
        .iter()
        .find(|m| m.outcome == "cancelled")
        .expect("cancelled metrics");
    assert!(m.interrupted);
    assert_eq!(m.error.as_deref(), Some("barge_in"));
    assert_eq!(m.stt_ms, Some(12.5), "stt_ms ging beim Cancel verloren");
    assert!(m.brain_first_delta_ms.is_some(), "brain_first_delta_ms ging verloren");
    assert!(m.tts_first_frame_ms.is_some(), "tts_first_frame_ms ging verloren");
    assert!(m.tts_audio_ms > 0.0, "tts_audio_ms ging verloren: {}", m.tts_audio_ms);
    assert!(m.tts_segments >= 1, "tts_segments ging verloren: {}", m.tts_segments);
    assert!(m.audio_frames > 0, "audio_frames ging verloren: {}", m.audio_frames);
    assert!(m.ttfa_ms.is_some(), "ttfa_ms fehlt");
    assert!(m.first_audio_handover_ms.is_some(), "first_audio_handover_ms fehlt");
    handle.shutdown().await;
}

/// RT-07: Speaking is entered only when the first non-empty audio chunk is
/// handed to the sink, not when the streaming TTS emits Start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rt_07_speaking_only_after_first_audio_chunk() {
    let mut cfg = base_config();
    cfg.voice.echo_mode = "headset".to_string();
    cfg.vad.adaptive_endpoint = false;
    cfg.vad.speech_end_ms = 300;
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let input_trait: Arc<dyn InputControl> = input.clone();
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(false));
    let stt_buffers = Arc::new(Mutex::new(Vec::<Vec<f32>>::new()));
    let (tts, _tts_calls, _tts_cancelled) = streaming_tts(1, 200, 320, 0);
    let (brain, _calls) = ScriptedBrain::new("Hallo Welt.");
    let handle = spawn_engine(
        cfg,
        EngineDeps {
            stt: Arc::new(RecordingStt::new(stt_buffers, &["Status bitte"], 0.0)),
            tts,
            brain: Arc::new(brain),
            sink,
            input: input_trait,
            wake: None,
            voice_id: None,
        },
    );
    let mut rx = handle.subscribe();
    wait_capturing(&handle).await;
    let turn_start = Instant::now();
    send_frames(&handle, vec![tone_frame(0.35); 10]).await;
    send_frames(&handle, silence_frames(12)).await;

    // Wait for the TTS stream start event (which precedes first audio by 320 ms).
    let mut stream_start_ts = None;
    let mut speaking_ts = None;
    let mut speaking_state_seen = false;
    let mut thinking_seen = false;
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut checked_thinking_during_delay = false;
    let mut stream_start_instant: Option<Instant> = None;
    loop {
        assert!(Instant::now() < deadline, "Timeout RT-07: {:#?}", handle.status());
        if stream_start_instant.is_none() && stream_start_ts.is_some() {
            stream_start_instant = Some(Instant::now());
        }
        if let Some(t0) = stream_start_instant {
            if !checked_thinking_during_delay && t0.elapsed() >= Duration::from_millis(100) {
                let st = handle.status();
                assert_ne!(st.state, VoiceState::Speaking, "Speaking wurde vor erstem Audio-Chunk gesetzt");
                assert_eq!(st.state, VoiceState::Thinking, "Status waehrend TTS-Delay muss Thinking sein");
                checked_thinking_during_delay = true;
            }
        }
        match tokio::time::timeout(Duration::from_millis(10), rx.recv()).await {
            Ok(Ok(ev)) => {
                if ev.kind == "voice.stream" && ev.data["phase"] == "start" {
                    stream_start_ts = Some(ev.ts_ms);
                }
                if ev.kind == "voice.state" {
                    let state = ev.data["state"].as_str().unwrap_or("");
                    if state == "thinking" {
                        thinking_seen = true;
                    }
                    if state == "speaking" {
                        speaking_state_seen = true;
                        speaking_ts = Some(ev.ts_ms);
                    }
                }
                if ev.kind == "voice.metrics"
                    && ev.data["outcome"] == "completed"
                    && stream_start_ts.is_some()
                    && speaking_state_seen
                {
                    break;
                }
            }
            _ => {}
        }
    }
    assert!(thinking_seen, "Thinking-Phase fehlt");
    assert!(checked_thinking_during_delay, "Delay-Pruefung wurde nicht ausgefuehrt");
    let _ = (speaking_ts, turn_start);
    let status = wait_status(&handle, Duration::from_secs(2), |s| {
        s.recent_metrics.last().map(|m| m.outcome == "completed").unwrap_or(false)
    })
    .await;
    let m = status.recent_metrics.last().unwrap();
    let ttfa = m.ttfa_ms.expect("ttfa_ms");
    let handover = m.first_audio_handover_ms.expect("first_audio_handover_ms");
    assert!(ttfa >= 280.0, "ttfa_ms zeigt kein TTS-Delay: {ttfa}");
    assert!(handover >= 280.0, "first_audio_handover_ms zeigt kein TTS-Delay: {handover}");
    assert!((ttfa - handover).abs() <= 100.0, "ttfa/handover passen nicht: {ttfa}/{handover}");
    assert!(m.tts_mock); // provider is mock but must be reported honestly
    handle.shutdown().await;
}

/// RT-08 (engine instrumentation): T1 VAD onset, T2 echo-guard decision,
/// T3 barge accept, T4 cancel and T5 queue clear are written in order to the
/// opt-in live diagnostics JSONL. T0/T6 remain acoustic loopback measurements.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rt_08_engine_instrumentation_emits_t1_to_t5() {
    let mut cfg = base_config();
    cfg.voice.echo_mode = "headset".to_string();
    cfg.vad.adaptive_endpoint = false;
    cfg.vad.speech_end_ms = 300;
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let input_trait: Arc<dyn InputControl> = input.clone();
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(true));
    let stt_buffers = Arc::new(Mutex::new(Vec::<Vec<f32>>::new()));
    let (brain, _calls) = ScriptedBrain::new(
        "Dies ist eine lange Antwort fuer den HF04 Instrumentierungstest. Sie bleibt waehrend der Unterbrechung aktiv und wird danach abgebrochen.",
    );
    let handle = spawn_engine(
        cfg,
        EngineDeps {
            stt: Arc::new(RecordingStt::new(stt_buffers, &["Status bitte", "Stopp"], 0.0)),
            tts: Arc::new(MockTts::new(45.0)),
            brain: Arc::new(brain),
            sink,
            input: input_trait,
            wake: None,
            voice_id: None,
        },
    );
    let diag = handle.live_diagnostics();
    let started = diag.start(20, false, json!({"test": "rt_08"}));
    let jsonl_path = started["jsonlPath"].as_str().expect("jsonlPath").to_string();
    wait_capturing(&handle).await;
    send_frames(&handle, vec![tone_frame(0.35); 10]).await;
    send_frames(&handle, silence_frames(12)).await;
    wait_status(&handle, Duration::from_secs(3), |s| s.state == VoiceState::Speaking).await;
    for _ in 0..12 {
        handle.audio_tx().send(tone_frame(0.35)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    wait_status(&handle, Duration::from_secs(2), |s| {
        s.recent_metrics.iter().any(|m| m.outcome == "cancelled")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let stop_status = diag.stop();
    assert_eq!(stop_status["ok"], true);
    let text = std::fs::read_to_string(&jsonl_path).expect("diag JSONL lesbar");
    let _ = std::fs::remove_file(&jsonl_path);
    let mut events: Vec<(u64, String, Value)> = Vec::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        if v["type"] == "event" {
            let name = v["event"].as_str().unwrap_or("").to_string();
            let t = v["t"].as_u64().unwrap_or(0);
            events.push((t, name, v["data"].clone()));
        }
    }
    let names: Vec<&str> = events.iter().map(|(_, n, _)| n.as_str()).collect();
    for required in [
        "barge_vad_onset",
        "echo_guard_decision",
        "barge_in",
        "cancel",
        "queue_cleared",
    ] {
        assert!(names.contains(&required), "Diag-Event fehlt: {required}; vorhanden: {names:?}");
    }
    let idx = |name: &str| names.iter().position(|n| *n == name).unwrap_or(usize::MAX);
    let (t1, t2, t3, t4, t5) = (
        idx("barge_vad_onset"),
        idx("echo_guard_decision"),
        idx("barge_in"),
        idx("cancel"),
        idx("queue_cleared"),
    );
    assert!(t1 < t2 && t2 < t3 && t3 < t4 && t4 < t5, "T1..T5 nicht in Reihenfolge: {t1},{t2},{t3},{t4},{t5}");
    let ts: Vec<u64> = [t1, t2, t3, t4, t5].iter().map(|i| events[*i].0).collect();
    assert!(ts.windows(2).all(|w| w[0] <= w[1]), "T1..T5 Zeitstempel nicht monoton: {ts:?}");
    handle.shutdown().await;
}

#[derive(Clone)]
struct MockOllamaState {
    requests: Arc<AtomicUsize>,
    first_closed: Arc<AtomicBool>,
}

async fn mock_ollama_chat(State(state): State<MockOllamaState>) -> Response {
    let n = state.requests.fetch_add(1, Ordering::SeqCst) + 1;
    let (tx, rx) = mpsc::channel::<Result<Vec<u8>, std::io::Error>>(4);
    let first_closed = state.first_closed.clone();
    tokio::spawn(async move {
        if n == 1 {
            let line = json!({
                "model": "test-model",
                "message": {"role": "assistant", "content": "", "thinking": "lange Ueberlegung"},
                "done": false
            })
            .to_string()
                + "\n";
            let _ = tx.send(Ok(line.into_bytes())).await;
            // Wait until the client drops the response body / connection.
            tx.closed().await;
            first_closed.store(true, Ordering::SeqCst);
        } else {
            for line in [
                json!({"message":{"role":"assistant","content":"Hallo "},"done":false}).to_string() + "\n",
                json!({"message":{"role":"assistant","content":"Welt."},"done":false}).to_string() + "\n",
                json!({"message":{"role":"assistant","content":""},"done":true}).to_string() + "\n",
            ] {
                if tx.send(Ok(line.into_bytes())).await.is_err() {
                    return;
                }
            }
        }
    });
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    Response::builder()
        .status(200)
        .header("content-type", "application/x-ndjson")
        .body(Body::from_stream(stream))
        .unwrap()
}

/// RT-09 (offline surrogate part): cancel reaches an Ollama-style HTTP
/// stream (client drops the response), ends the request, and the next chat
/// request is answered without a hanging runner. Real Ollama runner recovery
/// and the >18 s outlier remain pending for the released live phase.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rt_09_ollama_http_cancel_and_next_request_recovers() {
    let state = MockOllamaState {
        requests: Arc::new(AtomicUsize::new(0)),
        first_closed: Arc::new(AtomicBool::new(false)),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind mock ollama");
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/api/chat", post(mock_ollama_chat))
        .with_state(state.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base = format!("http://{addr}");
    let brain = Arc::new(
        OllamaBrainAdapter::new(&base, "test-model".to_string(), "SYSTEM".to_string(), 30_000)
            .expect("ollama adapter"),
    );
    let mut cfg = base_config();
    cfg.voice.echo_mode = "headset".to_string();
    cfg.vad.adaptive_endpoint = false;
    cfg.vad.speech_end_ms = 300;
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let input_trait: Arc<dyn InputControl> = input.clone();
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(false));
    let stt_buffers = Arc::new(Mutex::new(Vec::<Vec<f32>>::new()));
    let (tts, tts_calls, _tts_cancelled) = streaming_tts(1, 120, 0, 0);
    let handle = spawn_engine(
        cfg,
        EngineDeps {
            stt: Arc::new(RecordingStt::new(
                stt_buffers,
                &["Status bitte", "Stopp", "Status bitte"],
                0.0,
            )),
            tts,
            brain,
            sink,
            input: input_trait,
            wake: None,
            voice_id: None,
        },
    );
    wait_capturing(&handle).await;

    // (a) Start a turn that hangs in the Ollama-style thinking stream.
    send_frames(&handle, vec![tone_frame(0.35); 10]).await;
    send_frames(&handle, silence_frames(12)).await;
    wait_status(&handle, Duration::from_secs(2), |s| s.state == VoiceState::Thinking).await;
    let deadline = Instant::now() + Duration::from_secs(2);
    while state.requests.load(Ordering::SeqCst) < 1 {
        assert!(Instant::now() < deadline, "Mock-Ollama erhielt keine Anfrage");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    for _ in 0..8 {
        handle.audio_tx().send(tone_frame(0.35)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let cancelled = wait_status(&handle, Duration::from_secs(2), |s| {
        s.recent_metrics
            .iter()
            .any(|m| m.outcome == "cancelled" && m.error.as_deref() == Some("barge_in"))
    })
    .await;
    assert!(cancelled.recent_metrics.iter().any(|m| m.outcome == "cancelled"));
    assert_eq!(tts_calls.load(Ordering::SeqCst), 0, "TTS darf im Thinking-Cancel nicht starten");
    let deadline = Instant::now() + Duration::from_secs(2);
    while !state.first_closed.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "Client-Abbruch erreichte den HTTP-Stream nicht");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Finish the short barge command.
    for _ in 0..21 {
        handle.audio_tx().send(vec![0.0; 480]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(8)).await;
    }
    wait_status(&handle, Duration::from_secs(2), |s| {
        s.recent_metrics.last().map(|m| m.outcome == "stopped").unwrap_or(false)
    })
    .await;

    // (b/c/d) Next request is served normally, without runner hang.
    let second_start = Instant::now();
    send_frames(&handle, vec![tone_frame(0.35); 10]).await;
    send_frames(&handle, silence_frames(12)).await;
    let completed = wait_status(&handle, Duration::from_secs(3), |s| {
        s.recent_metrics.last().map(|m| m.outcome == "completed").unwrap_or(false)
    })
    .await;
    assert!(second_start.elapsed() < Duration::from_secs(3));
    assert_eq!(state.requests.load(Ordering::SeqCst), 2);
    let m = completed.recent_metrics.last().unwrap();
    assert_eq!(m.outcome, "completed");
    assert!(m.response_chars > 0, "Folgeantwort leer");
    handle.shutdown().await;
}

/// RT-10: barge-in during Thinking aborts the hanging brain without ever
/// entering Speaking or calling TTS.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rt_10_barge_in_thinking_aborts_brain_without_speaking() {
    let mut cfg = base_config();
    cfg.voice.echo_mode = "headset".to_string();
    cfg.vad.adaptive_endpoint = false;
    cfg.vad.speech_end_ms = 300;
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let input_trait: Arc<dyn InputControl> = input.clone();
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(false));
    let stt_buffers = Arc::new(Mutex::new(Vec::<Vec<f32>>::new()));
    let (brain, brain_started, brain_dropped, brain_calls) = HangingBrain::new();
    let tts_calls = Arc::new(AtomicUsize::new(0));
    let tts = Arc::new(LongToneTts {
        ms: 4_000,
        calls: tts_calls.clone(),
        info: ProviderInfo::mock("tts", "long-tone-rt10"),
    });
    let handle = spawn_engine(
        cfg,
        EngineDeps {
            stt: Arc::new(RecordingStt::new(stt_buffers, &["Status bitte", "Stopp"], 0.0)),
            tts,
            brain: Arc::new(brain),
            sink,
            input: input_trait,
            wake: None,
            voice_id: None,
        },
    );
    let mut rx = handle.subscribe();
    wait_capturing(&handle).await;
    send_frames(&handle, vec![tone_frame(0.35); 10]).await;
    send_frames(&handle, silence_frames(12)).await;
    wait_status(&handle, Duration::from_secs(2), |s| s.state == VoiceState::Thinking).await;
    let deadline = Instant::now() + Duration::from_secs(2);
    while !brain_started.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "HangingBrain wurde nicht gestartet");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    for _ in 0..8 {
        handle.audio_tx().send(tone_frame(0.35)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let status = wait_status(&handle, Duration::from_secs(2), |s| {
        s.recent_metrics
            .iter()
            .any(|m| m.outcome == "cancelled" && m.error.as_deref() == Some("barge_in"))
    })
    .await;
    assert_eq!(status.recent_metrics.last().unwrap().outcome, "cancelled");
    assert!(status.recent_metrics.last().unwrap().interrupted);
    // Finish the short barge command so the stop path completes cleanly.
    for _ in 0..21 {
        handle.audio_tx().send(vec![0.0; 480]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(8)).await;
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while !brain_dropped.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "Brain-Future wurde beim Cancel nicht abgebrochen");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(tts_calls.load(Ordering::SeqCst), 0, "TTS wurde im Thinking-Barge-in aufgerufen");
    let mut speaking_seen = false;
    let mut tts_audio_seen = false;
    while let Ok(ev) = rx.try_recv() {
        if ev.kind == "voice.state" && ev.data["state"] == "speaking" {
            speaking_seen = true;
        }
        if ev.kind == "voice.audio" && ev.data["source"] == "tts-output" {
            tts_audio_seen = true;
        }
        if ev.kind == "voice.tts" {
            tts_audio_seen = true;
        }
    }
    // Drain until the barge stop turn completes to ensure no late Speaking event.
    wait_status(&handle, Duration::from_secs(2), |s| {
        s.recent_metrics.last().map(|m| m.outcome == "stopped").unwrap_or(false)
    })
    .await;
    while let Ok(ev) = rx.try_recv() {
        if ev.kind == "voice.state" && ev.data["state"] == "speaking" {
            speaking_seen = true;
        }
        if ev.kind == "voice.audio" && ev.data["source"] == "tts-output" {
            tts_audio_seen = true;
        }
    }
    assert!(!speaking_seen, "Thinking-Barge-in wechselte faelschlich nach Speaking");
    assert!(!tts_audio_seen, "Thinking-Barge-in erzeugte TTS-Audio/Events");
    assert_eq!(brain_calls.load(Ordering::SeqCst), 1, "Barge-Stopp darf kein zweites Brain starten");
    assert_eq!(tts_calls.load(Ordering::SeqCst), 0);
    handle.shutdown().await;
}

/// RT-11 (offline part): 30 echo-only trials in speaker mode at different
/// coupling levels never trigger a barge-in, stopped turn or ghost turn; the
/// echo guard remains active with unchanged thresholds/AEC settings.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rt_11_speaker_echo_only_30_trials_no_barge() {
    let mut cfg = base_config();
    cfg.voice.echo_mode = "speaker".to_string();
    cfg.voice.echo_guard_db = -30.0;
    cfg.voice.echo_cancellation = true;
    cfg.voice.echo_residual_margin_db = 0.0;
    cfg.vad.speech_end_ms = 300;
    cfg.vad.pause_ms = 250;
    cfg.vad.adaptive_endpoint = false;
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let input_trait: Arc<dyn InputControl> = input.clone();
    let recorded = Arc::new(Mutex::new(Vec::<f32>::new()));
    let sample_rate = Arc::new(AtomicU32::new(0));
    let sink: Arc<dyn AudioSink> = Arc::new(EchoRecordingSink {
        inner: NullSink::new(true),
        recorded: recorded.clone(),
        sample_rate: sample_rate.clone(),
    });
    let stt_buffers = Arc::new(Mutex::new(Vec::<Vec<f32>>::new()));
    let tts_calls = Arc::new(AtomicUsize::new(0));
    let tts = Arc::new(LongToneTts {
        ms: 20_000,
        calls: tts_calls.clone(),
        info: ProviderInfo::mock("tts", "long-tone-rt11"),
    });
    let (brain, _calls) = ScriptedBrain::new("Lange Antwort fuer Echo-only.");
    let handle = spawn_engine(
        cfg,
        EngineDeps {
            stt: Arc::new(RecordingStt::new(stt_buffers, &["Status bitte"], 0.0)),
            tts,
            brain: Arc::new(brain),
            sink,
            input: input_trait,
            wake: None,
            voice_id: None,
        },
    );
    let mut rx = handle.subscribe();
    wait_capturing(&handle).await;
    send_frames(&handle, vec![tone_frame(0.35); 10]).await;
    send_frames(&handle, silence_frames(12)).await;
    wait_status(&handle, Duration::from_secs(3), |s| s.state == VoiceState::Speaking).await;
    let status = handle.status();
    assert!(status.settings.echo_cancellation);
    assert_eq!(status.settings.echo_mode, "speaker");
    assert_eq!(status.settings.echo_residual_margin_db, 0.0);
    assert_eq!(tts_calls.load(Ordering::SeqCst), 1);

    tokio::time::sleep(Duration::from_millis(40)).await;
    let sr = sample_rate.load(Ordering::SeqCst).max(1);
    let playback = recorded.lock().unwrap().clone();
    assert!(!playback.is_empty());
    let echo_full = resample_linear(&playback, sr, 16_000);
    let mut pos = 0usize;
    let levels_db = [-24.0_f32, -18.0, -12.0, -6.0, 0.0, 6.0];
    for _ in 0..40 {
        let mut frame = echo_frame_fn(&echo_full, &mut pos)();
        for sample in frame.iter_mut() {
            *sample *= 10.0_f32.powf(-12.0 / 20.0);
        }
        handle.audio_tx().send(frame).await.unwrap();
        tokio::time::sleep(Duration::from_millis(22)).await;
    }
    assert_eq!(handle.status().state, VoiceState::Speaking, "Warmup-Echo unterbrach");
    let mut detected = false;
    let mut cancelled = false;
    let mut stopped = false;
    for trial in 0..30usize {
        let gain = 10.0_f32.powf(levels_db[trial % levels_db.len()] / 20.0);
        for _ in 0..12 {
            let mut frame = echo_frame_fn(&echo_full, &mut pos)();
            for sample in frame.iter_mut() {
                *sample = (*sample * gain).clamp(-1.0, 1.0);
            }
            handle.audio_tx().send(frame).await.unwrap();
            tokio::time::sleep(Duration::from_millis(22)).await;
            while let Ok(ev) = rx.try_recv() {
                if ev.kind == "voice.barge_in" && ev.data["phase"] == "detected" {
                    detected = true;
                }
                if ev.kind == "voice.turn" && ev.data["phase"] == "cancelled" {
                    cancelled = true;
                }
                if ev.kind == "voice.metrics" && ev.data["outcome"] == "stopped" {
                    stopped = true;
                }
            }
        }
    }
    let final_status = handle.refresh_status().await;
    assert!(!detected, "Echo-only-Trial hat Barge-in ausgeloest");
    assert!(!cancelled, "Echo-only-Trial hat Turn abgebrochen");
    assert!(!stopped, "Echo-only-Trial endete als stopped/Geister-Turn");
    assert_eq!(final_status.echo.accepted_barge_ins, 0);
    assert_eq!(final_status.turn_count, 1, "Echo-only erzeugte einen Geister-Turn");
    assert_eq!(final_status.state, VoiceState::Speaking);
    assert_eq!(final_status.settings.echo_mode, "speaker");
    assert_eq!(final_status.settings.echo_residual_margin_db, 0.0);
    assert!(final_status.settings.echo_cancellation);
    handle.shutdown().await;
}
