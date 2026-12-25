use ferrum_voice::audio::read_wav_mono_f32;
use ferrum_voice::audio_io::{AudioSink, FileSink, InputControl, ManualInput, NullSink};
use ferrum_voice::config::EngineConfig;
use ferrum_voice::engine::{
    spawn_engine, EngineDeps, EngineHandle, EngineStatus, TurnMetrics, VoiceEvent, VoiceState,
};
use ferrum_voice::error::VoiceResult;
use ferrum_voice::providers::mock::{FailingBrain, FailingStt, FailingTts, MockBrain, MockStt, MockTts};
use ferrum_voice::providers::{
    BrainAdapter, BrainChunk, BrainRequest, ProviderInfo, SharedBrain, SharedStt, SharedTts, SttProvider,
    SttResult, TtsAudio, TtsProvider,
};
use serde_json::json;
use std::collections::VecDeque;
use std::f32::consts::PI;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc};

fn base_config() -> EngineConfig {
    let mut cfg = EngineConfig::default();
    cfg.voice.interrupted_hold_ms = 120;
    cfg.voice.barge_guard_ms = 0;
    cfg.voice.wake_followup_ms = 2_000;
    cfg.voice.wake_phrases = vec!["hey jarvis".to_string(), "jarvis".to_string()];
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

fn silence_frame() -> Vec<f32> {
    vec![0.0; 480]
}

fn tone_frames(n: usize) -> Vec<Vec<f32>> {
    vec![tone_frame(0.35); n]
}

fn silence_frames(n: usize) -> Vec<Vec<f32>> {
    vec![silence_frame(); n]
}

async fn send_frames(handle: &EngineHandle, frames: Vec<Vec<f32>>) {
    for frame in frames {
        handle.audio_tx().send(frame).await.expect("audio channel closed");
    }
}

async fn wait_capturing(handle: &EngineHandle) {
    wait_status(handle, Duration::from_secs(1), |s| s.capturing).await;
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
            panic!("Timeout beim Warten auf Status; letzter Status: {status:#?}");
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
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

async fn wait_event<F: Fn(&VoiceEvent) -> bool>(
    rx: &mut broadcast::Receiver<VoiceEvent>,
    timeout: Duration,
    predicate: F,
) -> Option<VoiceEvent> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(ev)) => {
                if predicate(&ev) {
                    return Some(ev);
                }
            }
            _ => return None,
        }
    }
}

fn state_of(ev: &VoiceEvent) -> Option<&str> {
    if ev.kind == "voice.state" {
        ev.data.get("state").and_then(|v| v.as_str())
    } else {
        None
    }
}

fn pos_of_state(events: &[VoiceEvent], state: &str) -> Option<usize> {
    events.iter().position(|e| state_of(e) == Some(state))
}

fn event_pos<F: Fn(&VoiceEvent) -> bool>(events: &[VoiceEvent], pred: F) -> Option<usize> {
    events.iter().position(pred)
}

fn spawn_with(
    cfg: EngineConfig,
    input: Arc<dyn InputControl>,
    sink: Arc<dyn AudioSink>,
    stt: SharedStt,
    tts: SharedTts,
    brain: SharedBrain,
) -> EngineHandle {
    spawn_engine(
        cfg,
        EngineDeps {
            stt,
            tts,
            brain,
            sink,
            input,
            wake: None,
            voice_id: None,
        },
    )
}

fn mock_spawn(cfg: EngineConfig, input: Arc<ManualInput>, sink: Arc<dyn AudioSink>) -> EngineHandle {
    let input_trait: Arc<dyn InputControl> = input.clone();
    spawn_with(
        cfg,
        input_trait,
        sink,
        Arc::new(MockStt::new("Status bitte")),
        Arc::new(MockTts::new(24.0)),
        Arc::new(MockBrain::new(1)),
    )
}

async fn ptt_turn_with_tones(handle: &EngineHandle, tone_count: usize) {
    handle.ptt(true).await.unwrap();
    assert!(handle.wait_for_state(VoiceState::Listening, Duration::from_secs(1)).await);
    wait_capturing(handle).await;
    send_frames(handle, tone_frames(tone_count)).await;
    handle.ptt(false).await.unwrap();
}

#[tokio::test]
async fn ptt_turn_mock_pipeline_emits_states_audio_and_metrics() {
    let dir = tempfile::tempdir().unwrap();
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let sink = Arc::new(FileSink::new(false));
    let sink_trait: Arc<dyn AudioSink> = sink.clone();
    let cfg = base_config();
    let handle = mock_spawn(cfg, input.clone(), sink_trait);
    let mut rx = handle.subscribe();

    handle.ptt(true).await.unwrap();
    assert!(handle.wait_for_state(VoiceState::Listening, Duration::from_secs(1)).await);
    wait_capturing(&handle).await;
    assert!(input.is_active());
    send_frames(&handle, tone_frames(25)).await;
    handle.ptt(false).await.unwrap();

    let status = wait_status(&handle, Duration::from_secs(5), |s| {
        s.last_metrics.is_some() && s.state == VoiceState::Idle
    })
    .await;
    assert!(!input.is_active(), "PTT-Aufnahme muss nach dem Loslassen stoppen");
    assert!(!status.capturing);
    let metrics: TurnMetrics = status.last_metrics.clone().unwrap();
    assert_eq!(metrics.outcome, "completed");
    assert!(metrics.error.is_none());
    assert!(metrics.speech_ms >= 700.0 && metrics.speech_ms <= 800.0, "speech_ms={}", metrics.speech_ms);
    assert!(metrics.stt_mock && metrics.tts_mock && metrics.brain_mock);
    assert!(metrics.stt_ms.is_some());
    assert!(metrics.brain_first_delta_ms.is_some());
    assert!(metrics.brain_total_ms.unwrap() > 0.0);
    assert!(metrics.tts_first_segment_ms.is_some());
    assert!(metrics.tts_segments >= 1);
    assert!(metrics.tts_audio_ms > 100.0);
    assert!(metrics.playback_ms > 100.0);
    assert!(metrics.audio_frames > 0);
    assert!(metrics.ttfa_ms.unwrap() >= 0.0);
    assert!(metrics.total_ms.unwrap() >= 0.0);
    assert!(metrics.transcript_chars > 0);
    assert!(metrics.response_chars > 0);
    assert_eq!(metrics.mode, "normal");
    assert!(metrics.stt_provider.as_deref().unwrap().contains("mock"));
    assert!(metrics.tts_provider.as_deref().unwrap().contains("mock"));
    assert!(metrics.brain_provider.as_deref().unwrap().contains("mock"));

    let events = collect_until(&mut rx, Duration::from_millis(300), |evs| {
        evs.iter().any(|e| e.kind == "voice.turn" && e.data.get("phase").and_then(|v| v.as_str()) == Some("final"))
            && evs.iter().any(|e| state_of(e) == Some("idle"))
    })
    .await;
    let listening = pos_of_state(&events, "listening").expect("listening event");
    let thinking = pos_of_state(&events, "thinking").expect("thinking event");
    let speaking = pos_of_state(&events, "speaking").expect("speaking event");
    let idle = pos_of_state(&events, "idle").expect("idle event");
    assert!(listening < thinking && thinking < speaking && speaking < idle);

    let stt_final = events
        .iter()
        .find(|e| e.kind == "voice.stt" && e.data.get("phase").and_then(|v| v.as_str()) == Some("final"))
        .expect("stt final");
    assert_eq!(stt_final.data["text"], "Status bitte");
    assert_eq!(stt_final.data["mock"], true);
    assert_eq!(stt_final.data["language"], "de");

    let tts_segments: Vec<&VoiceEvent> = events
        .iter()
        .filter(|e| e.kind == "voice.tts" && e.data.get("phase").and_then(|v| v.as_str()) == Some("segment"))
        .collect();
    assert!(!tts_segments.is_empty());
    assert_eq!(tts_segments[0].data["mock"], true);

    let audio_events: Vec<&VoiceEvent> = events.iter().filter(|e| e.kind == "voice.audio").collect();
    assert!(!audio_events.is_empty());
    let mic = audio_events
        .iter()
        .find(|e| e.data["source"] == "microphone")
        .expect("microphone audio frame");
    assert_eq!(mic.data["live"], true);
    assert_eq!(mic.data["bands"].as_array().unwrap().len(), 24);
    let tts_audio: Vec<&&VoiceEvent> = audio_events
        .iter()
        .filter(|e| e.data["source"] == "tts-output")
        .collect();
    assert!(!tts_audio.is_empty());
    assert_eq!(tts_audio[0].data["live"], false, "Dateisenke ist kein Live-Lautsprecher");
    assert_eq!(tts_audio[0].data["mock"], true);
    assert!(tts_audio.iter().any(|e| e.data["level"].as_f64().unwrap_or(0.0) > 0.0));
    assert!(tts_audio
        .iter()
        .any(|e| e.data["bands"].as_array().unwrap().iter().any(|v| v.as_f64().unwrap_or(0.0) > 0.05)));

    assert!(events.iter().any(|e| e.kind == "voice.brain"
        && e.data.get("phase").and_then(|v| v.as_str()) == Some("done")));
    assert!(events.iter().any(|e| e.kind == "voice.metrics"));
    assert!(events.iter().any(|e| e.kind == "voice.turn" && e.data["phase"] == "final" && e.data["outcome"] == "completed"));

    // FileSink WAV is a real playable file matching the reported duration.
    let wav_path = dir.path().join("out.wav");
    sink.save_wav(&wav_path).unwrap();
    let (samples, sr) = read_wav_mono_f32(&wav_path).unwrap();
    assert_eq!(sr, 22_050);
    let dur_ms = samples.len() as f64 * 1000.0 / sr as f64;
    assert!((dur_ms - metrics.playback_ms).abs() < 50.0, "dur={dur_ms} playback={}", metrics.playback_ms);
    assert!(samples.iter().any(|s| s.abs() > 0.05));

    handle.shutdown().await;
}

struct DelayedBrain {
    first: String,
    second: String,
    delay: Duration,
    info: ProviderInfo,
}

#[async_trait::async_trait]
impl BrainAdapter for DelayedBrain {
    fn info(&self) -> ProviderInfo {
        self.info.clone()
    }
    async fn respond(&self, _request: BrainRequest, tx: mpsc::Sender<BrainChunk>) -> VoiceResult<()> {
        let _ = tx.send(BrainChunk::Delta(self.first.clone())).await;
        tokio::time::sleep(self.delay).await;
        let _ = tx.send(BrainChunk::Delta(self.second.clone())).await;
        let _ = tx.send(BrainChunk::Done { meta: Some(json!({"test": true})) }).await;
        Ok(())
    }
}

struct RecordingTts {
    calls: Arc<Mutex<Vec<String>>>,
    info: ProviderInfo,
}

#[async_trait::async_trait]
impl TtsProvider for RecordingTts {
    fn info(&self) -> ProviderInfo {
        self.info.clone()
    }
    async fn synthesize(&self, text: &str, _speed: f32) -> VoiceResult<TtsAudio> {
        self.calls.lock().unwrap().push(text.to_string());
        let sr = 16_000_u32;
        let n = (sr as f32 * 0.25) as usize;
        let samples: Vec<f32> = (0..n)
            .map(|i| (2.0 * PI * 220.0 * i as f32 / sr as f32).sin() * 0.2)
            .collect();
        Ok(TtsAudio {
            samples,
            sample_rate: sr,
            provider: self.info.clone(),
            latency_ms: 1.0,
            duration_ms: 250.0,
        })
    }
}

#[tokio::test]
async fn streaming_tts_starts_before_brain_finishes() {
    let cfg = base_config();
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(false));
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let brain = DelayedBrain {
        first: "Erster Satz ist fertig. ".to_string(),
        second: "Zweiter Satz kommt spaeter. ".to_string(),
        delay: Duration::from_millis(220),
        info: ProviderInfo::mock("brain", "delayed-test-brain"),
    };
    let tts = RecordingTts {
        calls: calls.clone(),
        info: ProviderInfo::mock("tts", "recording-test-tts"),
    };
    let handle = spawn_with(
        cfg,
        input as Arc<dyn InputControl>,
        sink,
        Arc::new(MockStt::new("Status bitte")),
        Arc::new(tts),
        Arc::new(brain),
    );
    let mut rx = handle.subscribe();
    ptt_turn_with_tones(&handle, 20).await;
    let status = wait_status(&handle, Duration::from_secs(5), |s| {
        s.last_metrics.is_some() && s.state == VoiceState::Idle
    })
    .await;
    let metrics = status.last_metrics.unwrap();
    assert_eq!(metrics.outcome, "completed");
    assert!(metrics.brain_total_ms.unwrap() >= 180.0, "brain_total={:?}", metrics.brain_total_ms);
    assert!(metrics.brain_first_delta_ms.unwrap() < metrics.brain_total_ms.unwrap());
    let streamed_calls = calls.lock().unwrap().clone();
    assert_eq!(streamed_calls.len(), 2, "calls={streamed_calls:?}");
    assert_eq!(streamed_calls[0], "Erster Satz ist fertig.");
    assert_eq!(streamed_calls[1], "Zweiter Satz kommt spaeter.");
    assert_eq!(metrics.tts_segments, 2);

    let events = collect_until(&mut rx, Duration::from_millis(300), |evs| {
        evs.iter().any(|e| state_of(e) == Some("idle") && evs.iter().any(|x| x.kind == "voice.turn"))
    })
    .await;
    let first_segment = event_pos(&events, |e| {
        e.kind == "voice.tts" && e.data.get("phase").and_then(|v| v.as_str()) == Some("segment")
    })
    .expect("first tts segment event");
    let brain_done = event_pos(&events, |e| {
        e.kind == "voice.brain" && e.data.get("phase").and_then(|v| v.as_str()) == Some("done")
    })
    .expect("brain done event");
    assert!(
        first_segment < brain_done,
        "TTS-Segment 1 muss vor Brain-Ende gesendet werden (segment={first_segment}, brain_done={brain_done})"
    );
    assert_eq!(events[first_segment].data["text"], "Erster Satz ist fertig.");
    let brain_first = event_pos(&events, |e| {
        e.kind == "voice.brain" && e.data.get("phase").and_then(|v| v.as_str()) == Some("first_delta")
    })
    .expect("brain first delta event");
    assert!(brain_first < first_segment);
    handle.shutdown().await;
}

#[tokio::test]
async fn hands_free_vad_turn_without_ptt() {
    let mut cfg = base_config();
    cfg.voice.hands_free = true;
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(false));
    let handle = mock_spawn(cfg, input.clone(), sink);
    let mut rx = handle.subscribe();
    wait_capturing(&handle).await;
    assert!(input.is_active());

    // 360 ms speech followed by enough silence for VAD SpeechEnd (450 ms).
    send_frames(&handle, tone_frames(12)).await;
    send_frames(&handle, silence_frames(18)).await;

    let status = wait_status(&handle, Duration::from_secs(5), |s| {
        s.last_metrics.is_some() && s.state == VoiceState::FollowUp
    })
    .await;
    let metrics = status.last_metrics.unwrap();
    assert_eq!(metrics.outcome, "completed");
    assert!(metrics.speech_ms >= 500.0 && metrics.speech_ms <= 1000.0, "speech_ms={}", metrics.speech_ms);
    assert_eq!(metrics.mode, "normal");
    assert!(status.capturing, "Hands-free bleibt aktiv");
    assert!(input.is_active());
    assert_eq!(status.listen_mode, "followup");
    assert!(status.followup_remaining_ms.unwrap_or(0) > 0);
    let events = collect_until(&mut rx, Duration::from_millis(300), |evs| {
        evs.iter().any(|e| e.kind == "voice.turn" && e.data["phase"] == "final")
            && evs.iter().any(|e| state_of(e) == Some("follow_up"))
    })
    .await;
    assert!(pos_of_state(&events, "listening").is_some(), "VAD muss Listening ausloesen");
    assert!(events.iter().any(|e| e.kind == "voice.audio" && e.data["source"] == "microphone"));

    handle.set_hands_free(false).await.unwrap();
    wait_status(&handle, Duration::from_secs(1), |s| !s.capturing).await;
    assert!(!input.is_active());
    handle.shutdown().await;
}

struct SequenceBrain {
    replies: Mutex<VecDeque<String>>,
    info: ProviderInfo,
}

impl SequenceBrain {
    fn new(replies: &[&str]) -> Self {
        Self {
            replies: Mutex::new(replies.iter().map(|s| s.to_string()).collect()),
            info: ProviderInfo::mock("brain", "sequence-test-brain"),
        }
    }
}

#[async_trait::async_trait]
impl BrainAdapter for SequenceBrain {
    fn info(&self) -> ProviderInfo {
        self.info.clone()
    }
    async fn respond(&self, _request: BrainRequest, tx: mpsc::Sender<BrainChunk>) -> VoiceResult<()> {
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| "Fertig.".to_string());
        let _ = tx.send(BrainChunk::Delta(reply)).await;
        let _ = tx.send(BrainChunk::Done { meta: None }).await;
        Ok(())
    }
}

#[tokio::test]
async fn barge_in_interrupts_speaking_and_starts_new_turn() {
    const LONG: &str = "Dies ist ein langer erster Satz fuer den Barge-in Test und er dauert mehrere Sekunden.";
    const SHORT: &str = "Kurz und gut.";
    let mut cfg = base_config();
    cfg.voice.hands_free = true;
    cfg.voice.barge_in = true;
    cfg.voice.barge_guard_ms = 0;
    // Synthetic pure-tone barge test: isolate the pipeline/queue path from
    // AEC3 (which correctly suppresses a steady 220-Hz tone as mock-TTS echo
    // when the reference is continuously active). Echo protection is covered
    // by EX-01, RT-02 and RT-11 with the real speaker/headset configuration.
    cfg.voice.echo_mode = "off".to_string();
    cfg.vad.barge_in_min_ms = 240;
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(true));
    let handle = spawn_with(
        cfg,
        input,
        sink,
        Arc::new(MockStt::new("Status bitte")),
        Arc::new(MockTts::new(30.0)),
        Arc::new(SequenceBrain::new(&[LONG, SHORT])),
    );
    let mut rx = handle.subscribe();
    wait_capturing(&handle).await;

    // First utterance: hands-free VAD.
    send_frames(&handle, tone_frames(12)).await;
    send_frames(&handle, silence_frames(18)).await;
    assert!(
        handle.wait_for_state(VoiceState::Speaking, Duration::from_secs(3)).await,
        "erster Turn muss in Speaking wechseln"
    );

    let barge_start = Instant::now();
    // Real-time 30-ms cadence: enough speech candidate frames trigger barge-in
    // despite the first AEC/echo-guard transient frame, within the 350-ms window.
    for _ in 0..10 {
        handle.audio_tx().send(tone_frame(0.35)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let interrupted_events = collect_until(&mut rx, Duration::from_secs(1), |evs| {
        evs.iter().any(|e| state_of(e) == Some("interrupted"))
    })
    .await;
    assert!(
        interrupted_events.iter().any(|e| state_of(e) == Some("interrupted")),
        "Barge-in muss INTERRUPTED emittieren"
    );
    let interrupt_latency = barge_start.elapsed();
    assert!(
        interrupt_latency < Duration::from_millis(900),
        "Barge-in dauerte zu lange: {interrupt_latency:?}"
    );
    wait_status(&handle, Duration::from_secs(1), |s| s.state == VoiceState::Listening).await;

    // Continue the new user utterance and end it with silence (22 frames
    // cover the 600-ms barge endpoint incl. one AEC tail frame).
    send_frames(&handle, tone_frames(4)).await;
    send_frames(&handle, silence_frames(22)).await;
    let status = wait_status(&handle, Duration::from_secs(8), |s| {
        s.recent_metrics.len() >= 2 && s.state == VoiceState::FollowUp
    })
    .await;
    let first = &status.recent_metrics[0];
    let second = &status.recent_metrics[1];
    assert!(first.interrupted, "erster Turn muss interrupted sein: {first:#?}");
    assert_eq!(first.outcome, "cancelled");
    assert_eq!(first.error.as_deref(), Some("barge_in"));
    assert_eq!(second.outcome, "completed");
    assert_eq!(second.response_chars, SHORT.chars().count());
    let _ = interrupted_events;
    handle.shutdown().await;
}

#[tokio::test]
async fn explicit_interrupt_stops_speaking_immediately_and_holds_interrupted_state() {
    const LONG: &str = "Dies ist ein langer erster Satz fuer den Interrupt Test und er dauert mehrere Sekunden.";
    let mut cfg = base_config();
    cfg.voice.interrupted_hold_ms = 180;
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(true));
    let handle = spawn_with(
        cfg,
        input,
        sink,
        Arc::new(MockStt::new("Status bitte")),
        Arc::new(MockTts::new(30.0)),
        Arc::new(SequenceBrain::new(&[LONG, "Danach."])),
    );
    let mut rx = handle.subscribe();
    ptt_turn_with_tones(&handle, 20).await;
    assert!(handle.wait_for_state(VoiceState::Speaking, Duration::from_secs(3)).await);
    let started = Instant::now();
    handle.interrupt().await.unwrap();
    let events = collect_until(&mut rx, Duration::from_millis(500), |evs| {
        evs.iter().any(|e| state_of(e) == Some("interrupted"))
    })
    .await;
    let interrupted = events.iter().find(|e| state_of(e) == Some("interrupted"));
    assert!(interrupted.is_some(), "INTERRUPTED-Event fehlt");
    let latency = started.elapsed();
    assert!(latency < Duration::from_millis(250), "Interrupt-Latenz zu hoch: {latency:?}");
    assert_eq!(handle.status().state, VoiceState::Interrupted);
    assert!(
        events.iter().any(|e| e.kind == "voice.turn" && e.data["phase"] == "cancelled"),
        "voice.turn cancelled fehlt"
    );
    let status = wait_status(&handle, Duration::from_secs(2), |s| {
        s.state == VoiceState::Idle && s.last_metrics.is_some()
    })
    .await;
    let metrics = status.last_metrics.unwrap();
    assert!(metrics.interrupted);
    assert_eq!(metrics.outcome, "cancelled");
    assert_eq!(metrics.error.as_deref(), Some("interrupt"));
    handle.shutdown().await;
}

#[tokio::test]
async fn offline_and_gaming_modes_limit_capture_and_ptt_works_in_gaming() {
    let cfg = base_config();
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(false));
    let handle = mock_spawn(cfg, input.clone(), sink);
    let mut rx = handle.subscribe();

    handle.set_mode(ferrum_voice::engine::VoiceMode::Offline).await.unwrap();
    wait_status(&handle, Duration::from_secs(1), |s| s.state == VoiceState::Offline).await;
    assert!(!handle.status().capturing);
    assert!(!input.is_active());
    handle.ptt(true).await.unwrap();
    let err = wait_event(&mut rx, Duration::from_secs(1), |e| {
        e.kind == "voice.error" && e.data["code"] == "offline"
    })
    .await;
    assert!(err.is_some(), "PTT im Offline-Modus muss abgelehnt werden");
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(handle.status().state, VoiceState::Offline);
    assert!(!handle.status().ptt_down);

    handle.set_mode(ferrum_voice::engine::VoiceMode::Gaming).await.unwrap();
    wait_status(&handle, Duration::from_secs(1), |s| s.state == VoiceState::Gaming).await;
    assert!(!handle.status().capturing);
    handle.set_hands_free(true).await.unwrap();
    wait_status(&handle, Duration::from_secs(1), |s| s.hands_free).await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(handle.status().state, VoiceState::Gaming);
    assert!(!handle.status().capturing, "Gaming darf keinen Auto-Capture starten");
    assert!(!input.is_active());

    // Explicit PTT still works in gaming mode and returns to GAMING after the turn.
    handle.ptt(true).await.unwrap();
    assert!(handle.wait_for_state(VoiceState::Listening, Duration::from_secs(1)).await);
    wait_capturing(&handle).await;
    assert!(input.is_active());
    send_frames(&handle, tone_frames(18)).await;
    handle.ptt(false).await.unwrap();
    let status = wait_status(&handle, Duration::from_secs(5), |s| {
        s.state == VoiceState::Gaming && s.last_metrics.is_some()
    })
    .await;
    assert_eq!(status.last_metrics.unwrap().outcome, "completed");
    assert!(!status.capturing);
    assert!(!input.is_active());

    handle.set_mode(ferrum_voice::engine::VoiceMode::Normal).await.unwrap();
    wait_status(&handle, Duration::from_secs(1), |s| s.state == VoiceState::Idle).await;
    wait_status(&handle, Duration::from_secs(1), |s| s.capturing).await;
    assert!(input.is_active(), "Hands-free-Flag bleibt erhalten und greift wieder in Normal");
    handle.set_hands_free(false).await.unwrap();
    wait_status(&handle, Duration::from_secs(1), |s| !s.capturing).await;
    handle.shutdown().await;
}

async fn failing_turn_case(which: &str) -> (TurnMetrics, Vec<VoiceEvent>) {
    let cfg = base_config();
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(false));
    let stt: SharedStt = if which == "stt" {
        Arc::new(FailingStt::new())
    } else {
        Arc::new(MockStt::new("Status bitte"))
    };
    let tts: SharedTts = if which == "tts" {
        Arc::new(FailingTts::new())
    } else {
        Arc::new(MockTts::new(24.0))
    };
    let brain: SharedBrain = if which == "brain" {
        Arc::new(FailingBrain::new())
    } else {
        Arc::new(MockBrain::new(1))
    };
    let handle = spawn_with(cfg, input, sink, stt, tts, brain);
    let mut rx = handle.subscribe();
    ptt_turn_with_tones(&handle, 18).await;
    let status = wait_status(&handle, Duration::from_secs(5), |s| {
        s.last_metrics.is_some() && s.state == VoiceState::Idle
    })
    .await;
    let events = collect_until(&mut rx, Duration::from_millis(300), |evs| {
        evs.iter().any(|e| e.kind == "voice.turn" && e.data["phase"] == "final")
            && evs.iter().any(|e| state_of(e) == Some("idle"))
    })
    .await;
    handle.shutdown().await;
    (status.last_metrics.unwrap(), events)
}

#[tokio::test]
async fn provider_errors_are_reported_and_state_returns_to_idle() {
    for which in ["stt", "tts", "brain"] {
        let (metrics, events) = failing_turn_case(which).await;
        let expected_code = format!("{which}_failed");
        assert_eq!(metrics.outcome, "error", "{which}: {metrics:#?}");
        assert!(
            metrics.error.as_deref().unwrap_or("").contains(&expected_code),
            "{which}: error={:?}",
            metrics.error
        );
        let err_event = events.iter().find(|e| {
            e.kind == "voice.error" && e.data.get("context").and_then(|v| v.as_str()) == Some("turn")
        });
        assert!(err_event.is_some(), "{which}: voice.error fehlt");
        assert_eq!(err_event.unwrap().data["code"], expected_code.as_str());
        assert!(events.iter().any(|e| state_of(e) == Some("idle")));
    }
}

#[tokio::test]
async fn ptt_with_silence_does_not_start_turn_or_tts() {
    let cfg = base_config();
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(false));
    let handle = mock_spawn(cfg, input, sink);
    let mut rx = handle.subscribe();
    handle.ptt(true).await.unwrap();
    assert!(handle.wait_for_state(VoiceState::Listening, Duration::from_secs(1)).await);
    wait_capturing(&handle).await;
    send_frames(&handle, silence_frames(20)).await;
    handle.ptt(false).await.unwrap();
    let events = collect_until(&mut rx, Duration::from_secs(1), |evs| {
        evs.iter().any(|e| e.kind == "voice.turn" && e.data["phase"] == "empty")
    })
    .await;
    assert!(events.iter().any(|e| e.kind == "voice.turn" && e.data["phase"] == "empty"));
    assert!(!events.iter().any(|e| e.kind == "voice.tts"));
    assert!(!events.iter().any(|e| e.kind == "voice.stt"));
    wait_status(&handle, Duration::from_secs(1), |s| s.state == VoiceState::Idle && !s.capturing).await;
    assert!(handle.status().last_metrics.is_none());
    handle.shutdown().await;
}

struct ScriptedStt {
    replies: Mutex<VecDeque<String>>,
    calls: Arc<AtomicUsize>,
    info: ProviderInfo,
}

impl ScriptedStt {
    fn new(replies: &[&str]) -> Self {
        Self {
            replies: Mutex::new(replies.iter().map(|s| s.to_string()).collect()),
            calls: Arc::new(AtomicUsize::new(0)),
            info: ProviderInfo::mock("stt", "scripted-test-stt"),
        }
    }
}

#[async_trait::async_trait]
impl SttProvider for ScriptedStt {
    fn info(&self) -> ProviderInfo {
        self.info.clone()
    }
    async fn transcribe(&self, audio: &[f32], sample_rate: u32, _language: &str) -> VoiceResult<SttResult> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let text = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| "Status bitte".to_string());
        let audio_ms = audio.len() as f64 * 1000.0 / sample_rate.max(1) as f64;
        Ok(SttResult {
            text,
            provider: self.info.clone(),
            latency_ms: 2.0,
            audio_ms,
        })
    }
}

#[tokio::test]
async fn wake_word_gate_rejects_ambient_speech_and_accepts_command() {
    let mut cfg = base_config();
    cfg.voice.wake_word = true;
    cfg.voice.hands_free = false;
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(false));
    let stt = Arc::new(ScriptedStt::new(&["Wie ist das Wetter?", "Hey Jarvis, Status bitte"]));
    let calls = stt.calls.clone();
    let stt_shared: SharedStt = stt.clone();
    let handle = spawn_with(
        cfg,
        input,
        sink,
        stt_shared,
        Arc::new(MockTts::new(24.0)),
        Arc::new(MockBrain::new(1)),
    );
    let mut rx = handle.subscribe();
    wait_capturing(&handle).await;

    // 1) ambient speech without wake word -> no turn
    send_frames(&handle, tone_frames(12)).await;
    send_frames(&handle, silence_frames(16)).await;
    let wake = wait_event(&mut rx, Duration::from_secs(2), |e| e.kind == "voice.wake")
        .await
        .expect("voice.wake fehlt");
    assert_eq!(wake.data["matched"], false);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(handle.status().state, VoiceState::Idle);
    assert!(handle.status().last_metrics.is_none());

    // 2) wake word with command -> turn starts from pretranscribed command, no second STT
    send_frames(&handle, tone_frames(12)).await;
    send_frames(&handle, silence_frames(16)).await;
    let wake = wait_event(&mut rx, Duration::from_secs(2), |e| e.kind == "voice.wake")
        .await
        .expect("voice.wake fehlt");
    assert_eq!(wake.data["matched"], true);
    assert_eq!(wake.data["hasCommand"], true);
    assert_eq!(wake.data["phrase"], "hey jarvis");
    let status = wait_status(&handle, Duration::from_secs(5), |s| {
        s.last_metrics.is_some() && s.state == VoiceState::FollowUp
    })
    .await;
    assert_eq!(calls.load(Ordering::SeqCst), 2, "nur Wake-Gate-STT, kein zweites STT fuer den Befehl");
    let metrics = status.last_metrics.unwrap();
    assert_eq!(metrics.outcome, "completed");
    assert_eq!(metrics.transcript_chars, "Status bitte".chars().count());
    let events = collect_until(&mut rx, Duration::from_millis(300), |evs| {
        evs.iter().any(|e| e.kind == "voice.brain" && e.data["phase"] == "start")
            && evs.iter().any(|e| state_of(e) == Some("idle"))
    })
    .await;
    let brain_start = events
        .iter()
        .find(|e| e.kind == "voice.brain" && e.data["phase"] == "start")
        .expect("brain start");
    assert_eq!(brain_start.data["text"], "Status bitte");
    let stt_final = events
        .iter()
        .find(|e| e.kind == "voice.stt" && e.data["phase"] == "final")
        .expect("stt final");
    assert_eq!(stt_final.data["source"], "wake-gate");
    handle.shutdown().await;
}

#[tokio::test]
async fn wake_word_alone_then_followup_command_then_timeout() {
    let mut cfg = base_config();
    cfg.voice.wake_word = true;
    cfg.voice.hands_free = false;
    cfg.voice.wake_followup_ms = 1_500;
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(false));
    let stt = Arc::new(ScriptedStt::new(&["Hey Jarvis", "Und wie ist der Status?"]));
    let calls = stt.calls.clone();
    let stt_shared: SharedStt = stt.clone();
    let handle = spawn_with(
        cfg,
        input,
        sink,
        stt_shared,
        Arc::new(MockTts::new(24.0)),
        Arc::new(MockBrain::new(1)),
    );
    let mut rx = handle.subscribe();
    wait_capturing(&handle).await;

    send_frames(&handle, tone_frames(12)).await;
    send_frames(&handle, silence_frames(16)).await;
    let wake = wait_event(&mut rx, Duration::from_secs(2), |e| e.kind == "voice.wake")
        .await
        .expect("voice.wake fehlt");
    assert_eq!(wake.data["matched"], true);
    assert_eq!(wake.data["hasCommand"], false);
    wait_status(&handle, Duration::from_secs(1), |s| {
        s.state == VoiceState::Listening && s.listen_mode == "wake-followup"
    })
    .await;

    // Follow-up utterance within the wake window is treated as direct command.
    send_frames(&handle, tone_frames(12)).await;
    send_frames(&handle, silence_frames(18)).await;
    let status = wait_status(&handle, Duration::from_secs(5), |s| {
        s.last_metrics.is_some() && s.state == VoiceState::FollowUp
    })
    .await;
    assert_eq!(status.last_metrics.unwrap().outcome, "completed");
    assert_eq!(calls.load(Ordering::SeqCst), 2, "Wake-Gate + Follow-up-STT");
    let events = collect_until(&mut rx, Duration::from_millis(300), |evs| {
        evs.iter().any(|e| e.kind == "voice.stt" && e.data["phase"] == "final")
            && evs.iter().any(|e| state_of(e) == Some("idle"))
    })
    .await;
    let stt_final = events
        .iter()
        .find(|e| e.kind == "voice.stt" && e.data["phase"] == "final")
        .expect("stt final");
    assert_eq!(stt_final.data["text"], "Und wie ist der Status?");

    handle.shutdown().await;

    // Wake word alone, then silence -> window expires and state returns to idle.
    let mut cfg2 = base_config();
    cfg2.voice.wake_word = true;
    cfg2.voice.wake_followup_ms = 200;
    let input2 = Arc::new(ManualInput::microphone("Testmikrofon"));
    let sink2: Arc<dyn AudioSink> = Arc::new(NullSink::new(false));
    let stt2 = Arc::new(ScriptedStt::new(&["Hey Jarvis"]));
    let stt2_shared: SharedStt = stt2.clone();
    let handle2 = spawn_with(
        cfg2,
        input2,
        sink2,
        stt2_shared,
        Arc::new(MockTts::new(24.0)),
        Arc::new(MockBrain::new(1)),
    );
    wait_capturing(&handle2).await;
    send_frames(&handle2, tone_frames(12)).await;
    send_frames(&handle2, silence_frames(16)).await;
    wait_status(&handle2, Duration::from_secs(2), |s| {
        s.state == VoiceState::Listening && s.listen_mode == "wake-followup"
    })
    .await;
    let status2 = wait_status(&handle2, Duration::from_secs(2), |s| s.state == VoiceState::Idle).await;
    assert!(status2.last_metrics.is_none(), "Timeout darf keinen Turn starten");
    handle2.shutdown().await;
}

// ---------------------------------------------------------------- V03 tests

#[tokio::test]
async fn followup_window_accepts_command_without_wake_word_and_expires_to_idle() {
    let mut cfg = base_config();
    cfg.voice.hands_free = true;
    cfg.voice.wake_word = true;
    cfg.voice.wake_followup_ms = 600;
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(false));
    // No wake phrase in either utterance: wake_word enabled, but the STT gate is
    // skipped here because openWakeWord is simulated via wake-free follow-up.
    let handle = mock_spawn(cfg, input.clone(), sink);
    wait_capturing(&handle).await;

    // Wake word alone via STT gate -> Listening with follow-up window.
    let mut cfg2 = base_config();
    cfg2.voice.hands_free = true;
    cfg2.voice.wake_word = true;
    cfg2.voice.wake_followup_ms = 700;
    let input2 = Arc::new(ManualInput::microphone("Testmikrofon"));
    let sink2: Arc<dyn AudioSink> = Arc::new(NullSink::new(false));
    let stt = Arc::new(ScriptedStt::new(&["Hey Jarvis", "Wie ist der Status?", "Und die Temperatur?"]));
    let stt_shared: SharedStt = stt.clone();
    let handle2 = spawn_with(
        cfg2,
        input2,
        sink2,
        stt_shared,
        Arc::new(MockTts::new(24.0)),
        Arc::new(MockBrain::new(1)),
    );
    let mut rx = handle2.subscribe();
    wait_capturing(&handle2).await;
    send_frames(&handle2, tone_frames(12)).await;
    send_frames(&handle2, silence_frames(18)).await;
    let wake = wait_event(&mut rx, Duration::from_secs(2), |e| e.kind == "voice.wake" && e.data["matched"] == true)
        .await
        .expect("voice.wake fehlt");
    assert_eq!(wake.data["hasCommand"], false);
    assert_eq!(wake.data["engine"], "stt-gate");

    // First command (direct, no wake word) -> completed -> FollowUp.
    send_frames(&handle2, tone_frames(12)).await;
    send_frames(&handle2, silence_frames(18)).await;
    wait_status(&handle2, Duration::from_secs(5), |s| {
        s.last_metrics.is_some() && s.state == VoiceState::FollowUp
    })
    .await;

    // Second command inside the FollowUp window needs no wake word -> FollowUp again.
    send_frames(&handle2, tone_frames(12)).await;
    send_frames(&handle2, silence_frames(18)).await;
    let status = wait_status(&handle2, Duration::from_secs(5), |s| {
        s.recent_metrics.len() >= 2 && s.state == VoiceState::FollowUp
    })
    .await;
    assert_eq!(status.recent_metrics[1].outcome, "completed");

    // After the conversation window expires the engine returns to IDLE (wake gate).
    let idle = wait_status(&handle2, Duration::from_secs(3), |s| s.state == VoiceState::Idle).await;
    assert_eq!(idle.listen_mode, "wake");
    assert!(idle.followup_remaining_ms.is_none());
    handle.shutdown().await;
    handle2.shutdown().await;
}

#[tokio::test]
async fn muted_state_disables_microphone_and_ptt() {
    let mut cfg = base_config();
    cfg.voice.hands_free = true;
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(false));
    let handle = mock_spawn(cfg, input.clone(), sink);
    let mut rx = handle.subscribe();
    wait_capturing(&handle).await;

    handle.set_muted(true).await.unwrap();
    let status = wait_status(&handle, Duration::from_secs(1), |s| s.muted).await;
    assert_eq!(status.state, VoiceState::Muted);
    assert!(!status.capturing);
    assert!(!input.is_active());
    assert_eq!(status.listen_mode, "muted");
    assert!(rx
        .recv()
        .await
        .map(|e| e.kind != "voice.muted" || e.data["muted"] == true)
        .unwrap_or(true));

    // PTT is rejected while muted: the microphone is fully disabled.
    handle.ptt(true).await.unwrap();
    let err = wait_event(&mut rx, Duration::from_secs(1), |e| {
        e.kind == "voice.error" && e.data["code"] == "muted"
    })
    .await;
    assert!(err.is_some(), "PTT im Muted-Zustand muss abgelehnt werden");
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(handle.status().state, VoiceState::Muted);
    assert!(!input.is_active());

    handle.set_muted(false).await.unwrap();
    let status = wait_status(&handle, Duration::from_secs(1), |s| !s.muted).await;
    assert_eq!(status.state, VoiceState::Idle);
    wait_capturing(&handle).await;
    assert!(input.is_active());
    handle.shutdown().await;
}

#[tokio::test]
async fn clarification_asks_back_instead_of_calling_brain() {
    let cfg = base_config();
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(false));
    let stt = Arc::new(ScriptedStt::new(&["Wie ist die Temperatur vom gerade?"]));
    let handle = spawn_with(
        cfg,
        input,
        sink,
        stt as SharedStt,
        Arc::new(MockTts::new(24.0)),
        Arc::new(MockBrain::new(1)),
    );
    let mut rx = handle.subscribe();
    ptt_turn_with_tones(&handle, 18).await;
    let status = wait_status(&handle, Duration::from_secs(5), |s| {
        s.last_metrics.is_some() && s.state == VoiceState::Idle
    })
    .await;
    let metrics = status.last_metrics.unwrap();
    assert_eq!(metrics.outcome, "clarify");
    assert!(metrics.response_chars > 0);
    let events = collect_until(&mut rx, Duration::from_millis(400), |evs| {
        evs.iter().any(|e| state_of(e) == Some("idle") && evs.iter().any(|x| x.kind == "voice.turn"))
    })
    .await;
    let clarify = events
        .iter()
        .find(|e| e.kind == "voice.clarify")
        .expect("voice.clarify fehlt");
    assert_eq!(clarify.data["transcript"], "Wie ist die Temperatur vom gerade?");
    assert!(clarify.data["question"].as_str().unwrap().contains("Gerät"));
    assert!(events.iter().any(|e| e.kind == "voice.brain" && e.data["phase"] == "skipped"));
    assert!(!events.iter().any(|e| e.kind == "voice.brain" && e.data["phase"] == "start"));
    assert!(events.iter().any(|e| e.kind == "voice.tts" && e.data["phase"] == "segment"));
    handle.shutdown().await;
}

#[tokio::test]
async fn barge_in_stop_phrase_ends_turn_without_brain_or_tts() {
    const LONG: &str = "Dies ist ein langer erster Satz fuer den Stopp-Test und er dauert mehrere Sekunden.";
    let mut cfg = base_config();
    cfg.voice.hands_free = true;
    cfg.voice.barge_in = true;
    cfg.voice.barge_guard_ms = 0;
    // Synthetic pure-tone stop-phrase test; echo protection is covered by
    // EX-01, RT-02 and RT-11 with the real AEC configuration.
    cfg.voice.echo_mode = "off".to_string();
    cfg.vad.barge_in_min_ms = 120;
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(true));
    let stt = Arc::new(ScriptedStt::new(&["Status bitte", "Stopp."]));
    let brain = Arc::new(SequenceBrain::new(&[LONG, "Darf nicht gesprochen werden."]));
    let handle = spawn_with(
        cfg,
        input,
        sink,
        stt as SharedStt,
        Arc::new(MockTts::new(30.0)),
        brain,
    );
    let mut rx = handle.subscribe();
    wait_capturing(&handle).await;
    send_frames(&handle, tone_frames(12)).await;
    send_frames(&handle, silence_frames(18)).await;
    assert!(
        handle.wait_for_state(VoiceState::Speaking, Duration::from_secs(3)).await,
        "erster Turn muss in Speaking wechseln"
    );
    // Real-time 30-ms cadence: speech candidate triggers barge-in (>=120 ms),
    // then silence ends "Stopp." (22 frames cover the 600-ms endpoint + tail).
    for _ in 0..8 {
        handle.audio_tx().send(tone_frame(0.35)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    send_frames(&handle, silence_frames(22)).await;
    let status = wait_status(&handle, Duration::from_secs(6), |s| {
        s.recent_metrics.len() >= 2 && s.state == VoiceState::FollowUp
    })
    .await;
    let first = &status.recent_metrics[0];
    let second = &status.recent_metrics[1];
    assert!(first.interrupted);
    assert_eq!(second.outcome, "stopped");
    assert_eq!(second.response_chars, 0, "Stopp darf keine Antwort erzeugen");
    let events = collect_until(&mut rx, Duration::from_millis(300), |evs| {
        evs.iter().any(|e| e.kind == "voice.barge_in" && e.data["phase"] == "stop")
    })
    .await;
    let detected = events
        .iter()
        .find(|e| e.kind == "voice.barge_in" && e.data["phase"] == "detected")
        .expect("voice.barge_in detected fehlt");
    assert!(detected.data["latencyMs"].as_f64().unwrap() < 250.0);
    assert!(events.iter().any(|e| e.kind == "voice.barge_in" && e.data["phase"] == "stop"));
    handle.shutdown().await;
}

#[tokio::test]
async fn settings_update_persists_to_voice_settings_json() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = base_config();
    cfg.config_dir = Some(dir.path().to_path_buf());
    cfg.voice.hands_free = true;
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(false));
    let handle = mock_spawn(cfg, input, sink);
    wait_capturing(&handle).await;
    let patch = ferrum_voice::settings::SettingsPatch {
        volume: Some(0.75),
        tts_speed: Some(1.15),
        wake_sensitivity: Some(0.7),
        followup_ms: Some(9_000),
        wake_phrases: Some(vec!["hey jarvis".to_string(), "hallo ferrum".to_string()]),
        muted: Some(true),
        ..Default::default()
    };
    handle.update_settings(patch).await.unwrap();
    let status = wait_status(&handle, Duration::from_secs(2), |s| s.settings.volume == 0.75 && s.muted).await;
    assert_eq!(status.settings.tts_speed, 1.15);
    assert_eq!(status.settings.followup_ms, 9_000);
    assert_eq!(status.settings.wake_phrases, vec!["hey jarvis".to_string(), "hallo ferrum".to_string()]);
    assert!((status.settings.wake_threshold - (0.65 - 0.45 * 0.7)).abs() < 1e-4);
    assert_eq!(status.volume, 0.75);
    let file = dir.path().join("voice-settings.json");
    assert!(file.is_file(), "voice-settings.json muss geschrieben werden");
    let saved = ferrum_voice::settings::PersistedSettings::load(&file);
    assert_eq!(saved.volume, Some(0.75));
    assert_eq!(saved.tts_speed, Some(1.15));
    assert_eq!(saved.followup_ms, Some(9_000));
    assert_eq!(saved.wake_sensitivity, Some(0.7));
    let raw_json: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert!(raw_json.get("muted").is_none(), "muted ist Laufzeitzustand und wird nicht gespeichert");
    // A fresh config with persisted settings applied picks them up.
    let mut reloaded = base_config();
    saved.apply_to_config(&mut reloaded);
    assert_eq!(reloaded.tts.speed, 1.15);
    assert_eq!(reloaded.voice.volume, 0.75);
    assert_eq!(reloaded.voice.wake_followup_ms, 9_000);
    handle.shutdown().await;
}

/// Resource lifecycle is not conversation lifecycle: a turn that is only waiting
/// for the LLM has no TTS work, so the TTS models may be released.
#[tokio::test]
async fn tts_release_is_allowed_while_the_brain_is_still_thinking() {
    let (handle, brain_delay) = engine_with_delayed_brain(String::new()).await;
    ptt_turn_with_tones(&handle, 20).await;
    let status = wait_status(&handle, Duration::from_secs(2), |s| s.state == VoiceState::Thinking).await;
    assert!(status.turn_id.is_some());
    let status = handle.refresh_status().await;
    assert!(!status.tts_busy && !status.playback_active, "{status:#?}");
    assert!(handle.release_tts().await.unwrap().is_some(), "thinking alone must not block the unload");
    tokio::time::sleep(brain_delay).await;
    wait_status(&handle, Duration::from_secs(5), |s| s.last_metrics.is_some()).await;
}

#[tokio::test]
async fn tts_release_is_refused_once_answer_text_is_waiting_for_speech() {
    let (handle, _) = engine_with_delayed_brain("Erster Satz ist fertig. ".to_string()).await;
    ptt_turn_with_tones(&handle, 20).await;
    let deadline = Instant::now() + Duration::from_secs(2);
    while !handle.refresh_status().await.tts_busy {
        assert!(Instant::now() < deadline, "tts_busy never reported");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(handle.release_tts().await.unwrap().is_none(), "pending speech must block the unload");
}

async fn engine_with_delayed_brain(first: String) -> (EngineHandle, Duration) {
    let delay = Duration::from_millis(600);
    let brain = DelayedBrain {
        first,
        second: "Zweiter Satz kommt spaeter. ".to_string(),
        delay,
        info: ProviderInfo::mock("brain", "delayed-test-brain"),
    };
    let handle = spawn_with(
        base_config(),
        Arc::new(ManualInput::microphone("Testmikrofon")) as Arc<dyn InputControl>,
        Arc::new(NullSink::new(false)) as Arc<dyn AudioSink>,
        Arc::new(MockStt::new("Status bitte")),
        Arc::new(MockTts::new(24.0)),
        Arc::new(brain),
    );
    (handle, delay)
}
