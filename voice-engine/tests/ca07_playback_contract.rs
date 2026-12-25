//! CA07-D2 offline conformance tests:
//! - additive `voice.playback` started/ended/cancelled/error with turnId
//! - turn ID format and uniqueness across engine restarts
//! - preemption/interrupt/error correlation to turnId
//! - cognitive brain mode through JarvisBrainAdapter against a fake local
//!   platform server (no Ollama/Gateway/deterministic path, no retry)
//!
//! Everything here is offline/synthetic: no microphone, speaker, model or
//! productive service is used.

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::post;
use axum::{Json, Router};
use ferrum_voice::audio_io::{
    AudioSink, InputControl, ManualInput, NullSink, OutputInfo, PlaybackOutcome,
};
use ferrum_voice::config::EngineConfig;
use ferrum_voice::engine::{
    spawn_engine, EngineDeps, EngineHandle, EngineStatus, VoiceEvent,
};
use ferrum_voice::error::{VoiceError, VoiceResult};
use ferrum_voice::providers::brain_http::build_configured_brain;
use ferrum_voice::providers::mock::MockTts;
use ferrum_voice::providers::{
    BrainAdapter, BrainChunk, BrainRequest, ProviderInfo, SttProvider, SttResult,
};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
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
    cfg.brain.gateway_url = "http://127.0.0.1:19890".to_string();
    cfg
}

fn turn_id_valid(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
        && !id.starts_with("vpc_")
        && !id.starts_with("crd_")
        && !id.starts_with("Bearer ")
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
        ProviderInfo::mock("brain", "scripted-ca07")
    }

    async fn respond(&self, _request: BrainRequest, tx: mpsc::Sender<BrainChunk>) -> VoiceResult<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let _ = tx.send(BrainChunk::Delta(self.text.clone())).await;
        let _ = tx.send(BrainChunk::Done { meta: None }).await;
        Ok(())
    }
}

struct RecordingStt {
    replies: Mutex<VecDeque<String>>,
    calls: Arc<AtomicUsize>,
}

impl RecordingStt {
    fn new(replies: &[&str]) -> Self {
        Self {
            replies: Mutex::new(replies.iter().map(|s| s.to_string()).collect()),
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }
}

#[async_trait]
impl SttProvider for RecordingStt {
    fn info(&self) -> ProviderInfo {
        ProviderInfo::mock("stt", "recording-ca07")
    }

    async fn transcribe(&self, audio: &[f32], sample_rate: u32, _language: &str) -> VoiceResult<SttResult> {
        self.calls.fetch_add(1, Ordering::SeqCst);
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

/// Sink that always fails with a device/decoder error and never starts audio.
struct ErrorSink;

#[async_trait]
impl AudioSink for ErrorSink {
    fn info(&self) -> OutputInfo {
        OutputInfo {
            backend: "error-test".to_string(),
            device: "error-test".to_string(),
            live: false,
            mock: true,
        }
    }

    fn realtime(&self) -> bool {
        false
    }

    async fn play_chunk(
        &self,
        _pcm: Vec<f32>,
        _sample_rate: u32,
        _cancel: &CancellationToken,
    ) -> VoiceResult<PlaybackOutcome> {
        Err(VoiceError::new(
            "audio_output_error",
            "synthetic output device failure for CA07-D2",
        ))
    }

    fn stop(&self) {}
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

#[test]
fn ca07_fixture_and_contract_conformance() {
    let contract: Value = serde_json::from_str(include_str!("../../contracts/ferrum.voice.v1.json"))
        .expect("Vertrag JSON");
    let fixture: Value = serde_json::from_str(include_str!("../../contracts/ca07_voice_integration_fixture.json"))
        .expect("Fixture JSON");
    assert_eq!(fixture["synthetic"], true);
    assert_eq!(fixture["voice_contract_release"], contract["release"]);
    assert_eq!(contract["release"], "1.8.0");
    assert_eq!(contract["versioning"]["previous"], "1.7.0");

    // Turn ID fixtures satisfy the shared pattern and forbidden prefixes.
    let samples = fixture["turn_id"]["samples"].as_array().unwrap();
    assert!(!samples.is_empty());
    for s in samples {
        let id = s.as_str().unwrap();
        assert!(turn_id_valid(id), "ungueltige Fixture-Turn-ID: {id}");
    }
    let forbidden = fixture["turn_id"]["forbidden_prefixes"].as_array().unwrap();
    for f in forbidden {
        let prefix = f.as_str().unwrap();
        assert!(samples.iter().all(|s| !s.as_str().unwrap().starts_with(prefix)));
    }
    assert!(contract.to_string().contains("[A-Za-z0-9._:-]{1,64}"));

    // voice.playback is additive and documents all four phases.
    let playback_doc = contract["events"]["voice.playback"].as_str().expect("voice.playback im Vertrag");
    for phase in fixture["playback"]["required_phases"].as_array().unwrap() {
        assert!(
            playback_doc.contains(phase.as_str().unwrap()),
            "Phase fehlt in voice.playback: {phase}"
        );
    }
    assert!(playback_doc.contains("turnId") && playback_doc.contains("code"));
    assert!(contract["playback"]["ended"]
        .as_str()
        .unwrap()
        .contains("Queue"));

    // Correlation docs for preempted/interrupt/error.
    assert!(contract["events"]["voice.error"].as_str().unwrap().contains("turnId"));
    let barge_doc = contract["events"]["voice.barge_in"].as_str().unwrap();
    assert!(barge_doc.contains("preempted") && barge_doc.contains("turnId"));
    assert!(contract["events"]["voice.interrupt"].as_str().unwrap().contains("turnId"));
    let turn_doc = contract["events"]["voice.turn"].as_str().unwrap();
    assert!(turn_doc.contains("preempted") && turn_doc.contains("turnId"));

    // Cognitive adapter docs and shared token/platform constants.
    let cog = &contract["brain_adapters"]["cognitive"];
    assert_eq!(cog["provider"], "cognitive");
    let cog_text = cog.to_string();
    let fixture_cog = &fixture["cognitive"];
    assert!(cog_text.contains(fixture_cog["token_env"].as_str().unwrap()));
    assert!(cog_text.contains(fixture_cog["platform_url"].as_str().unwrap()));
    assert!(cog_text.contains("stiller Fallback"));

    // Fixture events themselves match the documented shape.
    for ev in fixture["playback"]["sample_events"].as_array().unwrap() {
        assert_eq!(ev["kind"], "voice.playback");
        let phase = ev["data"]["phase"].as_str().unwrap();
        assert!(fixture["playback"]["required_phases"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == phase));
        assert!(turn_id_valid(ev["data"]["turnId"].as_str().unwrap()));
        if phase == "error" {
            let code = ev["data"]["code"].as_str().unwrap();
            assert!(code.len() <= fixture["playback"]["error_code_max_len"].as_u64().unwrap() as usize);
        } else {
            assert!(ev["data"].get("code").is_none());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ca07_playback_started_then_ended_with_same_turn_id() {
    let cfg = base_config();
    let (brain, calls) = ScriptedBrain::new("Hallo Welt.");
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(false));
    let (handle, mut rx) = spawn_test_engine(cfg, Arc::new(brain), sink, &["Hallo"]);
    handle.ask_text("Hallo").await.unwrap();
    let events = collect_until(&mut rx, Duration::from_secs(4), |evs| {
        evs.iter().any(|e| e.kind == "voice.playback" && e.data["phase"] == "ended")
    })
    .await;
    let turn1 = turn_start_id(&events);
    assert!(turn_id_valid(&turn1), "Turn-ID ungueltig: {turn1}");
    let pb = playback_events(&events);
    let started: Vec<_> = pb.iter().filter(|e| e.data["phase"] == "started").collect();
    let ended: Vec<_> = pb.iter().filter(|e| e.data["phase"] == "ended").collect();
    assert_eq!(started.len(), 1, "genau ein playback started: {pb:?}");
    assert_eq!(ended.len(), 1, "genau ein playback ended: {pb:?}");
    assert_eq!(started[0].data["turnId"].as_str(), Some(turn1.as_str()));
    assert_eq!(ended[0].data["turnId"].as_str(), Some(turn1.as_str()));
    let idx = |needle: &VoiceEvent| events.iter().position(|e| std::ptr::eq(e, needle)).unwrap();
    assert!(idx(started[0]) < idx(ended[0]), "started muss vor ended liegen");
    assert!(pb.iter().all(|e| e.data["phase"] != "error"));
    assert!(calls.load(Ordering::SeqCst) >= 1);
    wait_status(&handle, Duration::from_secs(2), |s| {
        s.recent_metrics.iter().any(|m| m.outcome == "completed")
    })
    .await;
    handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ca07_playback_error_has_short_code_and_turn_id() {
    let cfg = base_config();
    let (brain, _calls) = ScriptedBrain::new("Hallo Welt.");
    let (handle, mut rx) = spawn_test_engine(cfg, Arc::new(brain), Arc::new(ErrorSink), &["Hallo"]);
    handle.ask_text("Hallo").await.unwrap();
    let events = collect_until(&mut rx, Duration::from_secs(4), |evs| {
        evs.iter().any(|e| e.kind == "voice.error")
            && evs.iter().any(|e| {
                e.kind == "voice.turn" && e.data["phase"] == "final" && e.data["outcome"] == "error"
            })
    })
    .await;
    let turn = turn_start_id(&events);
    let pb = playback_events(&events);
    let err = pb
        .iter()
        .find(|e| e.data["phase"] == "error")
        .unwrap_or_else(|| panic!("playback error fehlt: {pb:?}"));
    assert_eq!(err.data["turnId"].as_str(), Some(turn.as_str()));
    let code = err.data["code"].as_str().expect("error code");
    assert!(!code.is_empty() && code.len() <= 64, "code zu lang: {code}");
    assert!(pb.iter().all(|e| e.data["phase"] != "ended"));
    let voice_err = events
        .iter()
        .find(|e| e.kind == "voice.error")
        .expect("voice.error fehlt");
    assert_eq!(voice_err.data["turnId"].as_str(), Some(turn.as_str()));
    handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ca07_playback_cancelled_on_interrupt_with_turn_id() {
    let mut cfg = base_config();
    cfg.tts.provider = "mock".to_string();
    let (brain, _calls) = ScriptedBrain::new(
        "Dies ist eine lange Antwort fuer den CA07-D2 Interrupt-Test. Sie bleibt waehrend der Wiedergabe aktiv und wird dann ueber den Interrupt-Pfad beendet, damit cancelled und interrupt eindeutig derselben turnId zugeordnet sind.",
    );
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(true));
    let (handle, mut rx) = spawn_test_engine(cfg, Arc::new(brain), sink, &["Hallo"]);
    handle.ask_text("Hallo").await.unwrap();
    // Wait until playback actually started for this turn.
    let mut events: Vec<VoiceEvent> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(4);
    while !events
        .iter()
        .any(|e| e.kind == "voice.playback" && e.data["phase"] == "started")
    {
        assert!(Instant::now() < deadline, "playback started fehlt: {events:?}");
        match tokio::time::timeout(Duration::from_millis(50), rx.recv()).await {
            Ok(Ok(ev)) => events.push(ev),
            _ => {}
        }
    }
    let turn = turn_start_id(&events);
    handle.interrupt().await.unwrap();
    let tail = collect_until(&mut rx, Duration::from_secs(2), |evs| {
        evs.iter()
            .any(|e| e.kind == "voice.playback" && e.data["phase"] == "cancelled")
            && evs.iter().any(|e| e.kind == "voice.interrupt")
            && evs.iter().any(|e| e.kind == "voice.turn" && e.data["phase"] == "cancelled")
    })
    .await;
    events.extend(tail);
    let pb = playback_events(&events);
    let started = pb.iter().find(|e| e.data["phase"] == "started").expect("started");
    let cancelled = pb
        .iter()
        .find(|e| e.data["phase"] == "cancelled")
        .unwrap_or_else(|| panic!("playback cancelled fehlt: {pb:?}"));
    assert_eq!(started.data["turnId"].as_str(), Some(turn.as_str()));
    assert_eq!(cancelled.data["turnId"].as_str(), Some(turn.as_str()));
    assert!(pb.iter().all(|e| e.data["phase"] != "ended"), "cancelled statt ended");
    let interrupt = events
        .iter()
        .find(|e| e.kind == "voice.interrupt")
        .expect("voice.interrupt fehlt");
    assert_eq!(interrupt.data["turnId"].as_str(), Some(turn.as_str()));
    let cancelled_turn = events
        .iter()
        .find(|e| e.kind == "voice.turn" && e.data["phase"] == "cancelled")
        .expect("voice.turn cancelled fehlt");
    assert_eq!(cancelled_turn.data["turnId"].as_str(), Some(turn.as_str()));
    handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ca07_preemption_maps_old_turn_to_playback_cancel_and_barge_in() {
    let cfg = base_config();
    let (brain, _calls) = ScriptedBrain::new(
        "Dies ist eine lange Antwort fuer den CA07-D2 Preemption-Test. Sie bleibt waehrend der Wiedergabe aktiv und wird durch eine neue Texteingabe verdraengt. Die alte turnId muss in voice.turn preempted, voice.barge_in preempted und voice.playback cancelled erscheinen.",
    );
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(true));
    let (handle, mut rx) = spawn_test_engine(cfg, Arc::new(brain), sink, &["Hallo"]);
    handle.ask_text("Erster Turn").await.unwrap();
    let mut events: Vec<VoiceEvent> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(4);
    while !events
        .iter()
        .any(|e| e.kind == "voice.playback" && e.data["phase"] == "started")
    {
        assert!(Instant::now() < deadline, "playback started fehlt: {events:?}");
        match tokio::time::timeout(Duration::from_millis(50), rx.recv()).await {
            Ok(Ok(ev)) => events.push(ev),
            _ => {}
        }
    }
    let old_turn = turn_start_id(&events);
    handle.ask_text("Zweiter Turn").await.unwrap();
    let tail = collect_until(&mut rx, Duration::from_secs(2), |evs| {
        evs.iter().any(|e| {
            e.kind == "voice.turn" && e.data["phase"] == "preempted"
        }) && evs.iter().any(|e| {
            e.kind == "voice.barge_in" && e.data["phase"] == "preempted"
        }) && evs.iter().any(|e| {
            e.kind == "voice.playback" && e.data["phase"] == "cancelled"
        })
    })
    .await;
    events.extend(tail);
    let preempted_turn = events
        .iter()
        .find(|e| e.kind == "voice.turn" && e.data["phase"] == "preempted")
        .expect("voice.turn preempted fehlt");
    assert_eq!(preempted_turn.data["turnId"].as_str(), Some(old_turn.as_str()));
    let barge = events
        .iter()
        .find(|e| e.kind == "voice.barge_in" && e.data["phase"] == "preempted")
        .expect("voice.barge_in preempted fehlt");
    assert_eq!(barge.data["turnId"].as_str(), Some(old_turn.as_str()));
    let cancelled = playback_events(&events)
        .into_iter()
        .find(|e| e.data["phase"] == "cancelled" && e.data["turnId"] == old_turn.as_str())
        .expect("playback cancelled fuer alte turnId fehlt");
    assert_eq!(cancelled.data["turnId"].as_str(), Some(old_turn.as_str()));
    handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ca07_turn_ids_unique_across_restarts() {
    async fn one_turn() -> String {
        let cfg = base_config();
        let (brain, _calls) = ScriptedBrain::new("Hallo.");
        let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(false));
        let (handle, mut rx) = spawn_test_engine(cfg, Arc::new(brain), sink, &["Hallo"]);
        handle.ask_text("Hallo").await.unwrap();
        let events = collect_until(&mut rx, Duration::from_secs(3), |evs| {
            evs.iter().any(|e| e.kind == "voice.metrics" && e.data["outcome"] == "completed")
        })
        .await;
        let id = turn_start_id(&events);
        handle.shutdown().await;
        id
    }
    let a = one_turn().await;
    let b = one_turn().await;
    assert!(turn_id_valid(&a), "Turn-ID a ungueltig: {a}");
    assert!(turn_id_valid(&b), "Turn-ID b ungueltig: {b}");
    assert_ne!(a, b, "Turn-IDs muessen ueber Neustarts eindeutig sein");
    assert!(a.len() <= 64 && b.len() <= 64);
}

#[derive(Clone)]
struct FakePlatformState {
    requests: Arc<AtomicUsize>,
    auth: Arc<Mutex<Vec<String>>>,
    bodies: Arc<Mutex<Vec<Value>>>,
}

async fn fake_jarvis_ask(
    State(state): State<FakePlatformState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let n = state.requests.fetch_add(1, Ordering::SeqCst) + 1;
    state.auth.lock().unwrap().push(
        headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string(),
    );
    state.bodies.lock().unwrap().push(body);
    let sse = if n == 1 {
        let delta = json!({
            "proto": "ferrum.integration.v1",
            "type": "assistant.delta",
            "data": { "text": "Hallo von der Plattform." }
        });
        let done = json!({
            "proto": "ferrum.integration.v1",
            "type": "assistant.done",
            "data": { "text": "Hallo von der Plattform.", "kind": "answer", "trusted": true }
        });
        format!(
            ": open\n\nevent: assistant.delta\ndata: {delta}\n\nevent: assistant.done\ndata: {done}\n\n"
        )
    } else {
        let err = json!({
            "proto": "ferrum.integration.v1",
            "type": "assistant.error",
            "data": { "code": "brain_unavailable", "message": "synthetischer Fehler", "retryable": false }
        });
        format!("event: assistant.error\ndata: {err}\n\n")
    };
    Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .body(Body::from(sse))
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ca07_cognitive_mode_uses_platform_adapter_without_fallback_or_retry() {
    let state = FakePlatformState {
        requests: Arc::new(AtomicUsize::new(0)),
        auth: Arc::new(Mutex::new(Vec::new())),
        bodies: Arc::new(Mutex::new(Vec::new())),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind fake platform");
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/v1/jarvis/ask", post(fake_jarvis_ask))
        .with_state(state.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // Config validation and startup guards for cognitive mode.
    let token = "synthetic-voice-channel-token-0123456789";
    std::env::set_var("NORVAK_VOICE_CHANNEL_TOKEN", token);
    let mut cfg = base_config();
    cfg.brain.provider = "cognitive".to_string();
    cfg.brain.gateway_url = format!("http://{addr}");
    cfg.brain.token_env = "NORVAK_VOICE_CHANNEL_TOKEN".to_string();
    cfg.deterministic.enabled = true; // must be ignored by engine and startup
    cfg.validate().expect("cognitive config gueltig");

    let mut remote = cfg.clone();
    remote.brain.gateway_url = "http://192.0.2.10:19890".to_string();
    assert!(remote.validate().is_err(), "Nicht-Loopback-Plattform-URL muss abgelehnt werden");

    let mut gateway_token = cfg.clone();
    gateway_token.brain.token_env = "FERRUM_GATEWAY_TOKEN".to_string();
    assert!(gateway_token.validate().is_err(), "Gateway-Token darf nicht akzeptiert werden");

    let mut missing = cfg.clone();
    std::env::remove_var("CA07_TEST_MISSING_TOKEN");
    missing.brain.token_env = "CA07_TEST_MISSING_TOKEN".to_string();
    missing.validate().expect("leerer token_env ist nur beim Start ein Fehler");
    assert!(build_configured_brain(&missing).is_err(), "fehlendes Voice-Channel-Token muss beim Start scheitern");

    std::env::set_var("CA07_TEST_SHORT_TOKEN", "kurz");
    let mut short = cfg.clone();
    short.brain.token_env = "CA07_TEST_SHORT_TOKEN".to_string();
    assert!(build_configured_brain(&short).is_err(), "zu kurzes Voice-Channel-Token muss scheitern");

    let brain = build_configured_brain(&cfg).expect("cognitive brain");
    let info = brain.info();
    assert_eq!(info.id, "cognitive-runtime");
    assert_eq!(info.provider, "vortek-platform");
    assert!(!info.mock);

    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(false));
    let (handle, mut rx) = spawn_test_engine(cfg, brain, sink, &["Hallo"]);
    handle.ask_text("Hallo Plattform").await.unwrap();
    let events = collect_until(&mut rx, Duration::from_secs(4), |evs| {
        evs.iter().any(|e| {
            e.kind == "voice.playback"
                && e.data["phase"] == "ended"
        })
    })
    .await;
    let first_turn = turn_start_id(&events);
    assert!(turn_id_valid(&first_turn));
    let brain_start = events
        .iter()
        .find(|e| e.kind == "voice.brain" && e.data["phase"] == "start")
        .expect("voice.brain start fehlt");
    assert_eq!(brain_start.data["provider"], "vortek-platform");
    assert_eq!(brain_start.data["model"], "cognitive_runtime");
    assert_eq!(brain_start.data["turnId"].as_str(), Some(first_turn.as_str()));
    assert!(
        events.iter().all(|e| !(e.kind == "voice.router" && e.data["phase"] == "deterministic")),
        "deterministischer Pfad darf im Cognitive-Modus nicht laufen"
    );
    assert_eq!(state.requests.load(Ordering::SeqCst), 1);
    {
        let bodies = state.bodies.lock().unwrap();
        assert_eq!(bodies[0]["requestId"].as_str(), Some(first_turn.as_str()));
        assert_eq!(bodies[0]["voice"], true);
        assert_eq!(bodies[0]["stream"], true);
        let auth = state.auth.lock().unwrap();
        assert_eq!(auth[0], format!("Bearer {token}"));
    }
    wait_status(&handle, Duration::from_secs(2), |s| {
        s.recent_metrics.iter().any(|m| m.outcome == "completed")
    })
    .await;

    // Second turn: platform error with retryable:false must not be retried.
    handle.ask_text("Fehler bitte").await.unwrap();
    let events2 = collect_until(&mut rx, Duration::from_secs(4), |evs| {
        evs.iter().any(|e| e.kind == "voice.error")
    })
    .await;
    let second_turn = turn_start_id(&events2);
    assert_ne!(first_turn, second_turn);
    let err = events2.iter().find(|e| e.kind == "voice.error").expect("voice.error fehlt");
    assert_eq!(err.data["turnId"].as_str(), Some(second_turn.as_str()));
    assert_eq!(err.data["retryable"], false);
    assert!(events2.iter().any(|e| e.kind == "voice.turn" && e.data["phase"] == "final" && e.data["outcome"] == "error"));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        state.requests.load(Ordering::SeqCst),
        2,
        "kein automatischer Retry im Cognitive-Modus"
    );
    assert!(
        events2.iter().all(|e| !(e.kind == "voice.router" && e.data["phase"] == "deterministic")),
        "deterministischer Pfad darf auch im Fehlerfall nicht laufen"
    );
    handle.shutdown().await;
}

// ---------------------------------------------------------------------------
// CA07-D4B: deterministic regressions for the preemption arm/disarm race.
// ---------------------------------------------------------------------------

/// Old turn's `PlaybackArmGuard` drops after the new turn already armed the
/// same sink. The stale disarm must not clear the new turn's bridge, so the
/// new turn still receives `Started` and keeps its own signal channel.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ca07_stale_disarm_does_not_clear_new_turn_started() {
    use ferrum_voice::audio_io::{NullSink, PlaybackSignal};
    let sink = NullSink::new(false);
    let (tx1, mut rx1) = mpsc::unbounded_channel::<PlaybackSignal>();
    let (tx2, mut rx2) = mpsc::unbounded_channel::<PlaybackSignal>();
    let old_token = sink.arm_playback(tx1);
    let new_token = sink.arm_playback(tx2);
    assert_ne!(old_token, new_token, "jede Armung braucht ein eigenes Token");

    // Simulates the aborted old turn dropping its guard after the new arm.
    sink.disarm_playback(old_token);

    let cancel = CancellationToken::new();
    let outcome = sink
        .play_chunk(vec![0.1; 32], 8000, &cancel)
        .await
        .expect("play_chunk");
    assert_eq!(outcome, PlaybackOutcome::Played);
    assert!(rx1.try_recv().is_err(), "alter Kanal muss getrennt sein");
    assert_eq!(
        rx2.recv().await,
        Some(PlaybackSignal::Started),
        "neuer Turn darf sein started-Signal nicht verlieren"
    );
    while rx2.try_recv().is_ok() {}

    // The current token still disarms its own turn and stops further signals.
    sink.disarm_playback(new_token);
    let outcome = sink
        .play_chunk(vec![0.1; 32], 8000, &cancel)
        .await
        .expect("play_chunk");
    assert_eq!(outcome, PlaybackOutcome::Played);
    assert!(rx2.try_recv().is_err(), "nach disarm kein weiteres Signal");
}

/// Reverse ordering: old token was already disarmed when the new turn armed.
/// A second (stale) disarm of the old token must still leave the new turn
/// armed, and disarming the current token must close only the current channel.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ca07_stale_disarm_after_rearm_keeps_current_token_active() {
    use ferrum_voice::audio_io::{NullSink, PlaybackSignal};
    let sink = NullSink::new(false);
    let (tx1, mut rx1) = mpsc::unbounded_channel::<PlaybackSignal>();
    let old_token = sink.arm_playback(tx1);
    sink.disarm_playback(old_token);

    let (tx2, mut rx2) = mpsc::unbounded_channel::<PlaybackSignal>();
    let new_token = sink.arm_playback(tx2);
    sink.disarm_playback(old_token);

    let cancel = CancellationToken::new();
    let outcome = sink
        .play_chunk(vec![0.2; 64], 8000, &cancel)
        .await
        .expect("play_chunk");
    assert_eq!(outcome, PlaybackOutcome::Played);
    assert!(rx1.try_recv().is_err());
    assert_eq!(rx2.recv().await, Some(PlaybackSignal::Started));
    while rx2.try_recv().is_ok() {}
    sink.disarm_playback(new_token);
    assert!(rx2.try_recv().is_err());
}

/// Repeated preemption cycles on a realtime sink: every turn keeps exactly one
/// started and one terminal playback event under its own turnId. A late guard
/// drop of an old turn must not swallow the new turn's started/ended pair.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ca07_preemption_keeps_started_and_terminal_scoped_to_turn() {
    use ferrum_voice::audio_io::NullSink;
    let cfg = base_config();
    let (brain, calls) = ScriptedBrain::new(
        "CA07-D4B Preemption-Race-Test: jede Antwort bleibt waehrend der Wiedergabe aktiv und wird durch neue Eingaben verdraengt.",
    );
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(true));
    let (handle, mut rx) = spawn_test_engine(cfg, Arc::new(brain), sink, &["Hallo", "Hallo", "Hallo", "Hallo"]);
    let mut events: Vec<VoiceEvent> = Vec::new();

    for i in 1..=4 {
        handle.ask_text(&format!("Turn {i}")).await.unwrap();
        let tail = collect_until(&mut rx, Duration::from_secs(4), |evs| {
            evs.iter().any(|e| {
                e.kind == "voice.playback" && e.data["phase"] == "started"
            })
        })
        .await;
        assert!(
            tail.iter().any(|e| e.kind == "voice.playback" && e.data["phase"] == "started"),
            "Turn {i}: playback started fehlt"
        );
        events.extend(tail);
        if i < 4 {
            // Let the next ask preempt this turn while playback is still active.
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    let last_id = events
        .iter()
        .rev()
        .find(|e| e.kind == "voice.playback" && e.data["phase"] == "started")
        .and_then(|e| e.data["turnId"].as_str())
        .expect("letzte started turnId")
        .to_string();
    let tail = collect_until(&mut rx, Duration::from_secs(8), |evs| {
        evs.iter().any(|e| {
            e.kind == "voice.playback"
                && e.data["phase"] == "ended"
                && e.data["turnId"].as_str() == Some(last_id.as_str())
        })
    })
    .await;
    events.extend(tail);
    assert!(calls.load(Ordering::SeqCst) >= 4);

    let turn_ids: Vec<String> = events
        .iter()
        .filter(|e| e.kind == "voice.turn" && e.data["phase"] == "start")
        .filter_map(|e| e.data["turnId"].as_str().map(|s| s.to_string()))
        .collect();
    let mut unique: Vec<String> = turn_ids.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), turn_ids.len(), "turnIds muessen eindeutig sein");
    assert_eq!(unique.len(), 4, "vier Turns erwartet: {turn_ids:?}");

    let pb = playback_events(&events);
    for id in &unique {
        assert!(turn_id_valid(id), "ungueltige Turn-ID: {id}");
        let own: Vec<&VoiceEvent> = pb
            .iter()
            .copied()
            .filter(|e| e.data["turnId"].as_str() == Some(id.as_str()))
            .collect();
        let started: Vec<&VoiceEvent> = own.iter().copied().filter(|e| e.data["phase"] == "started").collect();
        let terminal: Vec<&VoiceEvent> = own
            .iter()
            .copied()
            .filter(|e| matches!(e.data["phase"].as_str(), Some("ended" | "cancelled" | "error")))
            .collect();
        assert_eq!(started.len(), 1, "Turn {id}: genau ein started, Events: {own:?}");
        assert_eq!(terminal.len(), 1, "Turn {id}: genau ein terminales Event, Events: {own:?}");
        let pos = |needle: &VoiceEvent| {
            events
                .iter()
                .position(|e| e.kind == needle.kind && e.data == needle.data)
                .unwrap()
        };
        assert!(pos(started[0]) < pos(terminal[0]), "Turn {id}: started muss vor terminal liegen");
        if id == &last_id {
            assert_eq!(terminal[0].data["phase"], "ended", "letzter Turn endet natuerlich");
        } else {
            assert_eq!(terminal[0].data["phase"], "cancelled", "preempted Turn endet cancelled");
        }
    }
    assert!(
        pb.iter().all(|e| e.data["turnId"].as_str().map(|id| unique.iter().any(|u| u == id)).unwrap_or(false)),
        "kein playback-Event darf einer fremden turnId zugeordnet sein: {pb:?}"
    );
    handle.shutdown().await;
}

// ---------------------------------------------------------------------------
// CA07-D4B contract hardening: snapshot seq boundary and incomplete SSE streams.
// ---------------------------------------------------------------------------

/// Deterministic SSE mock for incomplete / terminal stream cases.
async fn fake_jarvis_stream_cases(Json(body): Json<Value>) -> Response {
    let text = body.get("text").and_then(|v| v.as_str()).unwrap_or("");
    let delta = "event: assistant.delta\ndata: {\"proto\":\"ferrum.integration.v1\",\"type\":\"assistant.delta\",\"data\":{\"text\":\"Teilantwort\"}}\n\n";
    let state = "event: assistant.state\ndata: {\"proto\":\"ferrum.integration.v1\",\"type\":\"assistant.state\",\"data\":{\"state\":\"thinking\"}}\n\n";
    let done = "event: assistant.done\ndata: {\"proto\":\"ferrum.integration.v1\",\"type\":\"assistant.done\",\"data\":{\"text\":\"Hallo.\",\"kind\":\"answer\",\"trusted\":true,\"source\":\"jarvis\",\"mode\":\"LOCAL\"}}\n\n";
    let err = "event: assistant.error\ndata: {\"proto\":\"ferrum.integration.v1\",\"type\":\"assistant.error\",\"data\":{\"code\":\"brain_unavailable\",\"message\":\"synthetisch\",\"retryable\":false}}\n\n";
    let sse = match text {
        "delta_eof" => format!("{state}{delta}"),
        "state_eof" => state.to_string(),
        "error_terminal" => format!("{state}{delta}{err}"),
        "done_only" => done.to_string(),
        _ => String::new(),
    };
    Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .body(Body::from(sse))
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ca07_incomplete_sse_without_terminal_event_is_error_not_success() {
    use ferrum_voice::providers::brain_http::JarvisBrainAdapter;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake stream server");
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route("/v1/jarvis/ask", post(fake_jarvis_stream_cases));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let adapter = JarvisBrainAdapter::new(
        &format!("http://{addr}"),
        "synthetic-voice-channel-token-0123456789".to_string(),
        5000,
    )
    .expect("adapter");

    async fn run_case(
        adapter: &JarvisBrainAdapter,
        text: &str,
    ) -> (VoiceResult<()>, Vec<BrainChunk>) {
        let (tx, mut rx) = mpsc::channel(16);
        let request = BrainRequest {
            text: text.to_string(),
            turn_id: "turn-stream-case".to_string(),
            language: "de".to_string(),
            history: Vec::new(),
        };
        let result = adapter.respond(request, tx).await;
        let mut chunks = Vec::new();
        while let Ok(chunk) = rx.try_recv() {
            chunks.push(chunk);
        }
        (result, chunks)
    }

    let (res, chunks) = run_case(&adapter, "delta_eof").await;
    let err = res.expect_err("EOF nach Delta darf kein Erfolg sein");
    assert_eq!(err.code, "brain_stream_incomplete");
    assert!(!err.retryable, "unvollstaendiger Stream ist nicht retryable");
    assert!(chunks.iter().any(|c| matches!(c, BrainChunk::Delta(t) if t == "Teilantwort")));
    assert!(
        !chunks.iter().any(|c| matches!(c, BrainChunk::Done { .. })),
        "EOF nach Delta darf kein Done-Chunk erzeugen: {chunks:?}"
    );

    let (res, chunks) = run_case(&adapter, "state_eof").await;
    let err = res.expect_err("EOF ohne Terminalereignis muss fehlschlagen");
    assert_eq!(err.code, "brain_stream_incomplete");
    assert!(!chunks.iter().any(|c| matches!(c, BrainChunk::Done { .. })));

    let (res, chunks) = run_case(&adapter, "error_terminal").await;
    assert!(res.is_ok(), "assistant.error ist ein gueltiges terminales Ereignis");
    assert!(chunks.iter().any(|c| matches!(c, BrainChunk::Error(e) if e.code == "brain_unavailable")));
    assert!(!chunks.iter().any(|c| matches!(c, BrainChunk::Done { .. })));

    let (res, chunks) = run_case(&adapter, "done_only").await;
    assert!(res.is_ok(), "assistant.done ist ein gueltiges Erfolgsende");
    assert!(chunks.iter().any(|c| matches!(c, BrainChunk::Delta(t) if t == "Hallo.")));
    assert!(chunks.iter().any(|c| matches!(c, BrainChunk::Done { .. })));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ca07_snapshot_seq_is_exact_broadcast_boundary() {
    use ferrum_voice::providers::brain_http::SseDecoder;
    use ferrum_voice::server::start_http_server;
    use futures_util::StreamExt;

    let cfg = base_config();
    let text = "Dies ist eine lange Antwort fuer den CA07-D4B Snapshot-Sequenztest. Sie laeuft realtime, damit waehrend der Wiedergabe weitere Nicht-State-Events entstehen und der Snapshot die echte Broadcast-Sequenz tragen muss.";
    let (brain, calls) = ScriptedBrain::new(text);
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(true));
    let (handle, mut rx) = spawn_test_engine(cfg, Arc::new(brain), sink, &["Hallo"]);
    let token = "test-token-ca07d4b-snapshot-0123456789";
    let server = start_http_server("127.0.0.1:0", handle.clone(), token.to_string(), vec![])
        .await
        .expect("server start");

    handle.ask_text("Hallo").await.unwrap();
    let events = collect_until(&mut rx, Duration::from_secs(4), |evs| {
        evs.iter()
            .any(|e| e.kind == "voice.playback" && e.data["phase"] == "started")
    })
    .await;
    assert!(calls.load(Ordering::SeqCst) >= 1);
    assert!(
        events.iter().any(|e| e.kind == "voice.playback" && e.data["phase"] == "started"),
        "playback started fehlt"
    );
    let last_seen_seq = events.iter().map(|e| e.seq).max().expect("events");
    tokio::time::sleep(Duration::from_millis(80)).await;
    let status_seq_before = handle.status().seq;
    assert!(
        status_seq_before >= last_seen_seq,
        "status.seq muss jedem Broadcast-Event folgen: status={status_seq_before} last_seen={last_seen_seq}"
    );

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let response = client
        .get(format!("http://{}/v1/voice/events", server.addr))
        .bearer_auth(token)
        .header("Accept", "text/event-stream")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let mut stream = response.bytes_stream();
    let mut decoder = SseDecoder::default();
    let mut snapshot: Option<Value> = None;
    let mut next_live_seq: Option<u64> = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while (snapshot.is_none() || next_live_seq.is_none()) && tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Ok(Some(Ok(chunk))) = tokio::time::timeout(remaining, stream.next()).await else {
            break;
        };
        for ev in decoder.push(&chunk) {
            let value: Value = serde_json::from_str(&ev.data).expect("SSE data JSON");
            if value["type"] == "voice.snapshot" {
                snapshot = Some(value);
            } else if snapshot.is_some() && next_live_seq.is_none() {
                next_live_seq = value["seq"].as_u64();
            }
        }
    }
    let snapshot = snapshot.expect("voice.snapshot fehlt");
    let snap_seq = snapshot["seq"].as_u64().expect("snapshot seq");
    assert_eq!(snap_seq, snapshot["data"]["seq"].as_u64().expect("snapshot data.seq"));
    assert!(
        snap_seq >= status_seq_before && snap_seq >= last_seen_seq,
        "snapshot.seq muss die echte Broadcast-Sequenz sein: snap={snap_seq} status={status_seq_before} last_seen={last_seen_seq}"
    );
    // CA07-D4B: the serialized snapshot state must match the state at the
    // broadcast boundary, not a state from an event after snapshot.seq.
    let mut all_events = events.clone();
    let drain_deadline = Instant::now() + Duration::from_secs(2);
    while all_events.iter().map(|e| e.seq).max().unwrap_or(0) < snap_seq && Instant::now() < drain_deadline {
        match tokio::time::timeout(Duration::from_millis(100), rx.recv()).await {
            Ok(Ok(ev)) => all_events.push(ev),
            _ => break,
        }
    }
    let boundary_state = all_events
        .iter()
        .filter(|e| e.seq <= snap_seq && e.kind == "voice.state")
        .last()
        .expect("voice.state vor der Snapshot-Grenze fehlt");
    let data = &snapshot["data"];
    assert_eq!(data["state"], boundary_state.data["state"], "Snapshot-Zustand muss zur Grenze passen");
    assert_eq!(data["detail"], boundary_state.data["detail"], "Snapshot-Detail muss zur Grenze passen");
    assert_eq!(data["mode"], boundary_state.data["mode"], "Snapshot-Modus muss zur Grenze passen");
    assert_eq!(data["listen_mode"], boundary_state.data["listenMode"], "Snapshot-Listenmodus muss zur Grenze passen");
    assert_eq!(data["turn_id"], boundary_state.data["turnId"], "Snapshot-turnId muss zur Grenze passen");
    assert_eq!(data["capturing"], boundary_state.data["capturing"], "Snapshot-capturing muss zur Grenze passen");
    assert_eq!(data["muted"], boundary_state.data["muted"], "Snapshot-muted muss zur Grenze passen");

    let next_seq = next_live_seq.expect("naechstes Live-Event fehlt");
    assert_eq!(
        next_seq,
        snap_seq + 1,
        "initialer Anschluss darf kein Event verschlucken: snapshot={snap_seq} next={next_seq}"
    );

    handle.interrupt().await.unwrap();
    server.shutdown().await;
    handle.shutdown().await;
}
