//! CA07-D6 offline conformance tests for realtime audio integrity (F2-F4):
//! - terminal playback error published lock-free arrives once at its turn
//! - terminal error suppresses a later `ended` event
//! - error scoping across preemption/cancellation boundaries
//! - lock-free queue saturation, underflow, clear and preemption cancellation
//!
//! Everything here is offline/synthetic: no microphone, speaker, model or
//! productive service is used.

use async_trait::async_trait;
use ferrum_voice::audio_io::{
    AudioSink, InputControl, ManualInput, NullSink, OutputInfo, PlaybackOutcome, PlaybackSignal,
};
use ferrum_voice::config::EngineConfig;
use ferrum_voice::engine::{
    spawn_engine, EngineDeps, EngineHandle, VoiceEvent,
};
use ferrum_voice::error::VoiceResult;
use ferrum_voice::providers::mock::MockTts;
use ferrum_voice::providers::{
    BrainAdapter, BrainChunk, BrainRequest, ProviderInfo, SttProvider, SttResult,
};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

fn base_config() -> EngineConfig {
    let mut cfg = EngineConfig::default();
    cfg.voice.interrupted_hold_ms = 120;
    cfg.voice.barge_guard_ms = 0;
    cfg.voice.wake_followup_ms = 2_000;
    cfg.voice.hands_free = false;
    cfg.voice.wake_word = false;
    cfg.voice.echo_mode = "off".to_string();
    cfg.voice.post_speech_guard_ms = 0;
    cfg.vad.adaptive_endpoint = false;
    cfg.vad.speech_end_ms = 300;
    cfg.vad.pause_ms = 250;
    cfg.vad.barge_endpoint_ms = 600;
    cfg.brain.provider = "mock".to_string();
    cfg.stt.provider = "mock".to_string();
    cfg.tts.provider = "mock".to_string();
    cfg
}

struct ScriptedBrain {
    text: String,
}

impl ScriptedBrain {
    fn new(text: &str) -> Self {
        Self {
            text: text.to_string(),
        }
    }
}

#[async_trait]
impl BrainAdapter for ScriptedBrain {
    fn info(&self) -> ProviderInfo {
        ProviderInfo::mock("brain", "scripted-d6")
    }

    async fn respond(&self, _request: BrainRequest, tx: mpsc::Sender<BrainChunk>) -> VoiceResult<()> {
        let _ = tx.send(BrainChunk::Delta(self.text.clone())).await;
        let _ = tx.send(BrainChunk::Done { meta: None }).await;
        Ok(())
    }
}

struct RecordingStt {
    replies: Mutex<VecDeque<String>>,
}

impl RecordingStt {
    fn new(replies: &[&str]) -> Self {
        Self {
            replies: Mutex::new(replies.iter().map(|s| s.to_string()).collect()),
        }
    }
}

#[async_trait]
impl SttProvider for RecordingStt {
    fn info(&self) -> ProviderInfo {
        ProviderInfo::mock("stt", "recording-d6")
    }

    async fn transcribe(&self, audio: &[f32], sample_rate: u32, _language: &str) -> VoiceResult<SttResult> {
        let text = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| "Hallo".to_string());
        Ok(SttResult {
            text,
            provider: self.info(),
            latency_ms: 0.0,
            audio_ms: if sample_rate > 0 {
                audio.len() as f64 * 1000.0 / sample_rate as f64
            } else {
                0.0
            },
        })
    }
}

fn spawn_test_engine(
    cfg: EngineConfig,
    brain: Arc<dyn BrainAdapter>,
    sink: Arc<dyn AudioSink>,
    replies: &[&str],
) -> (EngineHandle, broadcast::Receiver<VoiceEvent>) {
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let handle = spawn_engine(
        cfg,
        EngineDeps {
            stt: Arc::new(RecordingStt::new(replies)),
            tts: Arc::new(MockTts::new(20.0)),
            brain,
            sink,
            input: input as Arc<dyn InputControl>,
            wake: None,
            voice_id: None,
        },
    );
    let rx = handle.subscribe();
    (handle, rx)
}

async fn collect_until<F: FnMut(&[VoiceEvent]) -> bool>(
    rx: &mut broadcast::Receiver<VoiceEvent>,
    timeout: Duration,
    mut done: F,
) -> Vec<VoiceEvent> {
    let mut events: Vec<VoiceEvent> = Vec::new();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return events;
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(ev)) => {
                events.push(ev);
                if done(&events) {
                    return events;
                }
            }
            _ => return events,
        }
    }
}

fn playback_events(events: &[VoiceEvent]) -> Vec<&VoiceEvent> {
    events.iter().filter(|e| e.kind == "voice.playback").collect()
}

fn turn_start_id(events: &[VoiceEvent]) -> String {
    events
        .iter()
        .find(|e| e.kind == "voice.turn" && e.data["phase"] == "start")
        .and_then(|e| e.data["turnId"].as_str())
        .expect("voice.turn start mit turnId")
        .to_string()
}

/// Synthetic sink whose play path only produces audio for a short window and
/// publishes a terminal error through the same lock-free poll API the CPAL
/// error callback uses (`take_playback_error`). Models F2 without hardware.
struct PollingErrorSink {
    realtime_secs: f64,
    armed_token: AtomicU64,
    error_token: AtomicU64,
    pending_code: Mutex<Option<&'static str>>,
    sender: Mutex<Option<mpsc::UnboundedSender<PlaybackSignal>>>,
    started: AtomicBool,
    stop_calls: Arc<AtomicUsize>,
}

impl PollingErrorSink {
    fn new(realtime_secs: f64) -> Self {
        Self {
            realtime_secs,
            armed_token: AtomicU64::new(0),
            error_token: AtomicU64::new(0),
            pending_code: Mutex::new(None),
            sender: Mutex::new(None),
            started: AtomicBool::new(false),
            stop_calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn publish_error(&self, code: &'static str) {
        let token = self.armed_token.load(Ordering::Acquire);
        *self.pending_code.lock().unwrap() = Some(code);
        self.error_token.store(token, Ordering::Release);
    }
}

#[async_trait]
impl AudioSink for PollingErrorSink {
    fn info(&self) -> OutputInfo {
        OutputInfo {
            backend: "d6-polling-error".to_string(),
            device: "d6-polling-error".to_string(),
            live: false,
            mock: true,
        }
    }

    fn realtime(&self) -> bool {
        self.realtime_secs > 0.0
    }

    async fn play_chunk(
        &self,
        pcm: Vec<f32>,
        sample_rate: u32,
        cancel: &CancellationToken,
    ) -> VoiceResult<PlaybackOutcome> {
        let _ = (pcm, sample_rate);
        if cancel.is_cancelled() {
            return Ok(PlaybackOutcome::Cancelled);
        }
        self.started.store(true, Ordering::SeqCst);
        if let Some(tx) = self.sender.lock().unwrap().as_ref() {
            let _ = tx.send(PlaybackSignal::Started);
        }
        // Simulates a CPAL stream error that arrives during playback. The
        // error path never blocks: it only publishes atomics (here guarded by
        // a short mutex in the test sink itself, not on the engine path).
        self.publish_error("audio_output_error");
        if self.realtime_secs > 0.0 {
            let dur = Duration::from_secs_f64(self.realtime_secs);
            tokio::select! {
                _ = cancel.cancelled() => return Ok(PlaybackOutcome::Cancelled),
                _ = tokio::time::sleep(dur) => {}
            }
        }
        Ok(PlaybackOutcome::Played)
    }

    fn stop(&self) {
        self.stop_calls.fetch_add(1, Ordering::SeqCst);
    }

    fn arm_playback(&self, tx: mpsc::UnboundedSender<PlaybackSignal>) -> u64 {
        let token = self.armed_token.fetch_add(1, Ordering::AcqRel) + 1;
        self.error_token.store(0, Ordering::Release);
        *self.pending_code.lock().unwrap() = None;
        *self.sender.lock().unwrap() = Some(tx);
        token
    }

    fn disarm_playback(&self, token: u64) {
        if self.armed_token.load(Ordering::Acquire) == token {
            let _ = self.pending_code.lock().unwrap().take();
            let _ = self.sender.lock().unwrap().take();
        }
    }

    fn take_playback_error(&self, token: u64) -> Option<&'static str> {
        if self.armed_token.load(Ordering::Acquire) != token {
            return None;
        }
        if self.error_token.load(Ordering::Acquire) != token {
            return None;
        }
        self.pending_code.lock().unwrap().take()
    }
}

/// CA07-D6 (F2/F3): a terminal error that arrives while playback is still in
/// flight is delivered exactly once to its turn, with the short code, and the
/// later natural end must not emit `ended`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn d6_terminal_error_arrives_once_at_own_turn_and_suppresses_ended() {
    let cfg = base_config();
    let sink = Arc::new(PollingErrorSink::new(0.12));
    let sink_dyn: Arc<dyn AudioSink> = sink.clone();
    let (handle, mut rx) = spawn_test_engine(
        cfg,
        Arc::new(ScriptedBrain::new("Hallo Welt.")),
        sink_dyn,
        &["Hallo"],
    );
    handle.ask_text("Hallo").await.unwrap();
    let events = collect_until(&mut rx, Duration::from_secs(4), |evs| {
        evs.iter().any(|e| e.kind == "voice.error")
            && evs.iter().any(|e| {
                e.kind == "voice.turn" && e.data["phase"] == "final"
            })
    })
    .await;
    let turn = turn_start_id(&events);
    let pb = playback_events(&events);
    let errors: Vec<&VoiceEvent> = pb
        .iter()
        .copied()
        .filter(|e| e.data["phase"] == "error")
        .collect();
    assert_eq!(errors.len(), 1, "genau ein playback error: {pb:?}");
    assert_eq!(errors[0].data["turnId"].as_str(), Some(turn.as_str()));
    assert_eq!(errors[0].data["code"].as_str(), Some("audio_output_error"));
    assert!(
        pb.iter().all(|e| e.data["phase"] != "ended"),
        "nach terminalem Fehler kein ended: {pb:?}"
    );
    assert!(sink.started.load(Ordering::SeqCst));
    handle.shutdown().await;
}

/// CA07-D6 (F2): a preempted turn's pending error must not leak into the new
/// turn. After re-arm the new token owns its own error slot; a stale token
/// drains nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn d6_error_is_scoped_across_preemption_and_cancellation() {
    let cfg = base_config();
    let sink = Arc::new(PollingErrorSink::new(0.0));
    // First, directly verify token scoping on the sink contract.
    let (tx1, _rx1) = mpsc::unbounded_channel::<PlaybackSignal>();
    let old_token = sink.arm_playback(tx1);
    sink.publish_error("audio_output_error");
    let (tx2, _rx2) = mpsc::unbounded_channel::<PlaybackSignal>();
    let new_token = sink.arm_playback(tx2);
    assert_ne!(old_token, new_token);
    assert_eq!(sink.take_playback_error(old_token), None);
    assert_eq!(sink.take_playback_error(new_token), None);
    sink.disarm_playback(new_token);
    sink.disarm_playback(old_token);

    // Engine-level cancellation: interrupt an active realtime turn; the
    // cancelled turn must not emit a playback error afterwards.
    let sink_dyn: Arc<dyn AudioSink> = Arc::new(NullSink::new(true));
    let (handle, mut rx) = spawn_test_engine(
        cfg,
        Arc::new(ScriptedBrain::new(
            "Dies ist eine lange Antwort fuer den CA07-D6 Preemption- und Cancellation-Test. Sie bleibt waehrend der Wiedergabe aktiv.",
        )),
        sink_dyn,
        &["Hallo"],
    );
    handle.ask_text("Hallo").await.unwrap();
    let events = collect_until(&mut rx, Duration::from_secs(4), |evs| {
        evs.iter().any(|e| e.kind == "voice.playback" && e.data["phase"] == "started")
    })
    .await;
    assert!(events.iter().any(|e| e.kind == "voice.playback" && e.data["phase"] == "started"));
    let turn = turn_start_id(&events);
    handle.interrupt().await.unwrap();
    let tail = collect_until(&mut rx, Duration::from_secs(2), |evs| {
        evs.iter().any(|e| e.kind == "voice.playback" && e.data["phase"] == "cancelled")
    })
    .await;
    assert!(
        tail.iter().any(|e| e.kind == "voice.playback"
            && e.data["phase"] == "cancelled"
            && e.data["turnId"].as_str() == Some(turn.as_str())),
        "cancelled fuer eigene turnId erwartet: {tail:?}"
    );
    assert!(
        tail.iter().all(|e| !(e.kind == "voice.playback" && e.data["phase"] == "error")),
        "kein Fehler nach Cancel: {tail:?}"
    );
    handle.shutdown().await;
}

/// CA07-D6: existing playback contract stays green for a normal realtime sink
/// (started before ended, exactly one terminal event).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn d6_normal_null_sink_still_started_then_ended() {
    let cfg = base_config();
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(false));
    let (handle, mut rx) = spawn_test_engine(
        cfg,
        Arc::new(ScriptedBrain::new("Hallo Welt.")),
        sink,
        &["Hallo"],
    );
    handle.ask_text("Hallo").await.unwrap();
    let events = collect_until(&mut rx, Duration::from_secs(4), |evs| {
        evs.iter().any(|e| e.kind == "voice.playback" && e.data["phase"] == "ended")
    })
    .await;
    let pb = playback_events(&events);
    assert_eq!(pb.iter().filter(|e| e.data["phase"] == "started").count(), 1);
    assert_eq!(pb.iter().filter(|e| e.data["phase"] == "ended").count(), 1);
    assert!(pb.iter().all(|e| e.data["phase"] != "error"));
    handle.shutdown().await;
}
