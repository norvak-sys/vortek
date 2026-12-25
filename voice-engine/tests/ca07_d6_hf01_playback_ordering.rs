//! CA07-D6-HF01 offline regression tests for playback lifecycle ordering.
//! Deterministic on a single-threaded runtime: the producer completes the
//! playback and calls `playback_ended` before the signal task runs.
//! Offline/synthetic only: no microphone, speaker, model or service.

use async_trait::async_trait;
use ferrum_voice::audio_io::{AudioSink, InputControl, ManualInput, NullSink};
use ferrum_voice::config::EngineConfig;
use ferrum_voice::engine::{spawn_engine, EngineDeps, EngineHandle, VoiceEvent};
use ferrum_voice::error::VoiceResult;
use ferrum_voice::providers::mock::MockTts;
use ferrum_voice::providers::{
    BrainAdapter, BrainChunk, BrainRequest, ProviderInfo, SttProvider, SttResult,
};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};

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

#[async_trait]
impl BrainAdapter for ScriptedBrain {
    fn info(&self) -> ProviderInfo {
        ProviderInfo::mock("brain", "scripted-hf01")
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

#[async_trait]
impl SttProvider for RecordingStt {
    fn info(&self) -> ProviderInfo {
        ProviderInfo::mock("stt", "recording-hf01")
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
            stt: Arc::new(RecordingStt {
                replies: Mutex::new(replies.iter().map(|s| s.to_string()).collect()),
            }),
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

/// CA07-D6-HF01 regression (B1): on a single-threaded runtime the producer
/// finishes playback and calls `playback_ended` before the signal task reads
/// the queued `Started`. The terminal `ended` event must still be published,
/// exactly once, after `started` and for the same turn.
#[tokio::test(flavor = "current_thread")]
async fn hf01_ended_before_started_processed_keeps_terminal_event() {
    let cfg = base_config();
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(false));
    let (handle, mut rx) = spawn_test_engine(
        cfg,
        Arc::new(ScriptedBrain {
            text: "Hallo Welt.".to_string(),
        }),
        sink,
        &["Hallo"],
    );
    handle.ask_text("Hallo").await.unwrap();
    let events = collect_until(&mut rx, Duration::from_secs(4), |evs| {
        evs.iter()
            .any(|e| e.kind == "voice.playback" && e.data["phase"] == "ended")
    })
    .await;
    let pb: Vec<&VoiceEvent> = events.iter().filter(|e| e.kind == "voice.playback").collect();
    let turn = events
        .iter()
        .find(|e| e.kind == "voice.turn" && e.data["phase"] == "start")
        .and_then(|e| e.data["turnId"].as_str())
        .expect("voice.turn start")
        .to_string();
    let started: Vec<&VoiceEvent> = pb.iter().copied().filter(|e| e.data["phase"] == "started").collect();
    let ended: Vec<&VoiceEvent> = pb.iter().copied().filter(|e| e.data["phase"] == "ended").collect();
    assert_eq!(started.len(), 1, "genau ein started: {pb:?}");
    assert_eq!(ended.len(), 1, "genau ein ended (terminal nicht verlieren): {pb:?}");
    assert_eq!(started[0].data["turnId"].as_str(), Some(turn.as_str()));
    assert_eq!(ended[0].data["turnId"].as_str(), Some(turn.as_str()));
    let started_pos = events.iter().position(|e| e.kind == "voice.playback" && e.data["phase"] == "started").unwrap();
    let ended_pos = events.iter().position(|e| e.kind == "voice.playback" && e.data["phase"] == "ended").unwrap();
    assert!(started_pos < ended_pos, "started muss vor ended veroeffentlicht werden: {pb:?}");
    assert!(pb.iter().all(|e| e.data["phase"] != "error" && e.data["phase"] != "cancelled"));
    handle.shutdown().await;
}
