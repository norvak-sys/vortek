//! V04 integration tests: config defaults, voice-profile routing, performance
//! profiles, conversation-end behaviour and settings propagation.
//! These tests use mocks/synthetic frames only (no microphone, no GPU, no
//! speaker) and are explicitly labelled as simulation.

use ferrum_voice::audio_io::{AudioSink, FileSink, InputControl, ManualInput};
use ferrum_voice::config::EngineConfig;
use ferrum_voice::engine::{spawn_engine, EngineDeps, EngineHandle, EngineStatus, VoiceState};
use ferrum_voice::performance::{self, PerformanceProfile};
use ferrum_voice::error::VoiceResult;
use ferrum_voice::providers::mock::{MockBrain, MockStt, MockTts};
use ferrum_voice::providers::{BrainAdapter, BrainChunk, BrainRequest, ProviderInfo};
use ferrum_voice::settings::SettingsPatch;
use ferrum_voice::voice_profiles::{self, TtsEngineKind};
use std::f32::consts::PI;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn tone_frames(n: usize) -> Vec<Vec<f32>> {
    vec![
        (0..480)
            .map(|i| (2.0 * PI * 220.0 * i as f32 / 16_000.0).sin() * 0.35)
            .collect::<Vec<f32>>();
        n
    ]
}

fn silence_frames(n: usize) -> Vec<Vec<f32>> {
    vec![vec![0.0; 480]; n]
}

struct LongBrain;

#[async_trait::async_trait]
impl BrainAdapter for LongBrain {
    fn info(&self) -> ProviderInfo {
        ProviderInfo::mock("brain", "scripted-v04-long")
    }

    async fn respond(&self, _request: BrainRequest, tx: tokio::sync::mpsc::Sender<BrainChunk>) -> VoiceResult<()> {
        let _ = tx
            .send(BrainChunk::Delta(
                "Dies ist ein langer erster Satz fuer den Barge-in Test und er dauert mehrere Sekunden.".to_string(),
            ))
            .await;
        let _ = tx.send(BrainChunk::Done { meta: None }).await;
        Ok(())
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

fn write_file(path: &Path) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, b"x").unwrap();
}

fn fake_v04_models(root: &Path) {
    let v04 = root.join("v04");
    // Piper profiles
    for rel in [
        "piper/thorsten_cc0/de_DE-thorsten_cc0-medium.onnx",
        "piper/kerstin/de_DE-kerstin-medium.onnx",
        "piper/thorsten_emotional/de_DE-thorsten_emotional-medium.onnx",
    ] {
        write_file(&v04.join(rel));
    }
    // Canora German
    write_file(&v04.join("canora/model_quantized.onnx"));
    write_file(&v04.join("canora/config.json"));
    write_file(&v04.join("canora/g2p_de.py"));
    write_file(&v04.join("canora/voices/lena.bin"));
    write_file(&v04.join("canora/voices/jonas.bin"));
    // Qwen3-TTS + dummy interpreter/sidecar
    write_file(&v04.join("qwen3-tts-0.6b/config.json"));
    write_file(&v04.join("qwen3-tts-0.6b/model.safetensors"));
    write_file(&v04.join("qwen3-tts-0.6b/speech_tokenizer/model.safetensors"));
    write_file(&root.join("fake_python.exe"));
    write_file(&root.join("qwen_worker.py"));
}

fn model_config(root: &Path) -> EngineConfig {
    let mut cfg = EngineConfig::default();
    cfg.models_dir = Some(root.join("v01"));
    cfg.performance.qwen_python = root.join("fake_python.exe").to_string_lossy().to_string();
    cfg.performance.qwen_script = root.join("qwen_worker.py").to_string_lossy().to_string();
    cfg
}

#[test]
fn example_config_has_v04_defaults_and_validates() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("config/voice-engine.example.toml");
    let cfg = EngineConfig::load(&path).expect("Beispielkonfiguration muss laden");
    assert_eq!(cfg.tts.engine, "auto");
    assert_eq!(cfg.tts.voice_profile, "kokoro_victoria");
    assert!(cfg.tts.prosody_enabled);
    assert!(cfg.tts.base_sentence_pause_ms > 0);
    assert!(cfg.vad.noise_gate);
    assert!(cfg.vad.adaptive_endpoint);
    assert!(cfg.vad.end_extension_ms > 0);
    assert!(cfg.vad.max_end_ms >= cfg.vad.speech_end_ms);
    assert_eq!(cfg.performance.profile, "balanced");
    assert!(cfg.performance.min_free_vram_mb >= 512);
    assert!(cfg.voice.post_speech_guard_ms > 0);
    assert!(cfg.voice.echo_attenuation_db < 0.0);
    assert!(!cfg.voice.conversation_end_phrases.is_empty());
    cfg.validate().expect("V04-Beispielkonfiguration muss gueltig sein");
}

#[test]
fn performance_profiles_control_allowed_engines_and_chunks() {
    let quality = performance::plan(PerformanceProfile::Quality, 2200, 220);
    assert!(quality.allow_gpu);
    assert!(quality.allowed_engines.iter().any(|e| e == "qwen3"));
    assert_eq!(performance::first_chunk_limit(PerformanceProfile::Quality, 0), 110);
    // V06B: BALANCED uses Qwen3-TTS 0.6B Base via audio.cpp on CUDA.
    let balanced = performance::plan(PerformanceProfile::Balanced, 2200, 220);
    assert!(balanced.allow_gpu);
    assert!(balanced.allowed_engines.iter().any(|e| e == "audiocpp"));
    assert!(balanced.allowed_engines.iter().any(|e| e == "canora"));
    assert!(!balanced.allowed_engines.iter().any(|e| e == "qwen3"));
    assert_eq!(performance::first_chunk_limit(PerformanceProfile::Balanced, 0), 64);
    assert_eq!(performance::first_chunk_limit(PerformanceProfile::Balanced, 200), 64);
    // V06B: GAMING/ECO use CPU engines and unload the audio.cpp/CUDA worker.
    for profile in [PerformanceProfile::Gaming, PerformanceProfile::Eco] {
        let p = performance::plan(profile, 2200, 220);
        assert!(!p.allow_gpu);
        assert!(p.allowed_engines.iter().any(|e| e == "pocket"));
        assert!(p.allowed_engines.iter().any(|e| e == "piper"));
        assert!(!p.allowed_engines.iter().any(|e| e == "audiocpp"));
        assert_eq!(p.qwen_idle_unload_ms, 0);
    }
}

#[test]
fn voice_routing_respects_profile_and_model_availability() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fake_v04_models(root);
    let mut cfg = model_config(root);

    // Quality + all models present + engine auto -> Qwen3 profile.
    cfg.performance.profile = "quality".to_string();
    let q = voice_profiles::resolve_voice(&cfg, "auto", PerformanceProfile::Quality, "auto");
    assert_eq!(q.profile_id, "qwen_ryan");
    assert_eq!(q.engine, "qwen3");
    assert!(q.fallback_used);

    // Balanced -> Canora CPU (explicit profile).
    let b = voice_profiles::resolve_voice(&cfg, "jonas", PerformanceProfile::Balanced, "auto");
    assert_eq!(b.profile_id, "jonas");
    assert_eq!(b.engine, "canora");
    assert_eq!(b.canora_voice.as_deref(), Some("jonas"));

    // Gaming -> Qwen/Canora request degrades to a Piper profile.
    let g = voice_profiles::resolve_voice(&cfg, "qwen_ryan", PerformanceProfile::Gaming, "auto");
    assert_eq!(g.engine, "piper");
    assert_eq!(g.profile_id, "thorsten");
    assert!(g.fallback_used);
    let ge = voice_profiles::resolve_voice(&cfg, "lena", PerformanceProfile::Gaming, "auto");
    assert_eq!(ge.engine, "piper");
    assert_eq!(ge.profile_id, "kerstin");

    // Engine override piper keeps a female profile female.
    let p = voice_profiles::resolve_voice(&cfg, "lena", PerformanceProfile::Balanced, "piper");
    assert_eq!(p.engine, "piper");
    assert_eq!(p.profile_id, "kerstin");

    // Missing Canora -> Piper fallback.
    std::fs::remove_file(root.join("v04/canora/model_quantized.onnx")).unwrap();
    let fb = voice_profiles::resolve_voice(&cfg, "jonas", PerformanceProfile::Balanced, "auto");
    assert_eq!(fb.engine, "piper");
    assert_eq!(fb.profile_id, "thorsten");
    assert!(fb.fallback_used);

    // All profiles stay licence-reviewed and non-empty.
    for profile in voice_profiles::PROFILES {
        assert!(!profile.license.is_empty());
        assert!(!profile.description.is_empty());
        assert!(matches!(
            profile.engine,
            TtsEngineKind::Kokoro | TtsEngineKind::Pocket | TtsEngineKind::Piper | TtsEngineKind::Canora | TtsEngineKind::Qwen3 | TtsEngineKind::AudioCpp
        ));
    }
}

fn spawn_mock(
    cfg: EngineConfig,
    input: Arc<ManualInput>,
    sink: Arc<dyn AudioSink>,
    stt: Arc<dyn ferrum_voice::providers::SttProvider>,
) -> EngineHandle {
    let input_trait: Arc<dyn InputControl> = input.clone();
    spawn_engine(
        cfg,
        EngineDeps {
            stt,
            tts: Arc::new(MockTts::new(24.0)),
            brain: Arc::new(MockBrain::new(1)),
            sink,
            input: input_trait,
            wake: None,
            voice_id: None,
        },
    )
}

fn base_mock_config(dir: &Path) -> EngineConfig {
    let mut cfg = EngineConfig::default();
    cfg.config_dir = Some(dir.to_path_buf());
    cfg.voice.interrupted_hold_ms = 120;
    cfg.voice.barge_guard_ms = 0;
    cfg.voice.wake_followup_ms = 2_000;
    cfg.voice.hands_free = false;
    cfg.voice.wake_word = false;
    cfg.tts.min_chunk_chars = 8;
    cfg.brain.provider = "mock".to_string();
    cfg.stt.provider = "mock".to_string();
    cfg.tts.provider = "mock".to_string();
    cfg
}

async fn run_ptt(handle: &EngineHandle) {
    handle.ptt(true).await.unwrap();
    assert!(handle.wait_for_state(VoiceState::Listening, Duration::from_secs(1)).await);
    for frame in tone_frames(20) {
        handle.audio_tx().send(frame).await.unwrap();
    }
    handle.ptt(false).await.unwrap();
}

#[tokio::test]
async fn conversation_end_phrase_returns_to_idle_without_followup() {
    // Testart: Simulation (Mock-STT/Brain/TTS, synthetische 220-Hz-Frames, FileSink).
    let dir = tempfile::tempdir().unwrap();
    let cfg = base_mock_config(dir.path());
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let sink: Arc<dyn AudioSink> = Arc::new(FileSink::new(false));
    let stt = Arc::new(MockStt::with_replies(vec!["Danke.".to_string()], "Status bitte", 0));
    let handle = spawn_mock(cfg, input, sink, stt);
    handle.set_hands_free(true).await.unwrap();

    run_ptt(&handle).await;
    let status = wait_status(&handle, Duration::from_secs(5), |s| {
        s.last_metrics.as_ref().map(|m| m.outcome == "ended").unwrap_or(false) && s.state == VoiceState::Idle
    })
    .await;
    let metrics = status.last_metrics.clone().unwrap();
    assert_eq!(metrics.outcome, "ended");
    assert!(metrics.tts_segments == 0, "Abschlussphrase darf keine TTS erzeugen");
    assert_eq!(status.turn_count, 1);
    assert_ne!(status.state, VoiceState::FollowUp, "kein Folgefragefenster nach Gespraechsende");
    assert_eq!(status.followup_remaining_ms, None);
    handle.shutdown().await;
}

#[tokio::test]
async fn normal_turn_still_uses_followup_and_increments_turn_count() {
    // Testart: Simulation (Mock-STT/Brain/TTS, synthetische Frames, FileSink).
    let dir = tempfile::tempdir().unwrap();
    let cfg = base_mock_config(dir.path());
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let sink: Arc<dyn AudioSink> = Arc::new(FileSink::new(false));
    let stt = Arc::new(MockStt::new("Status bitte"));
    let handle = spawn_mock(cfg, input, sink, stt);
    handle.set_hands_free(true).await.unwrap();

    run_ptt(&handle).await;
    let status = wait_status(&handle, Duration::from_secs(5), |s| {
        s.last_metrics.as_ref().map(|m| m.outcome == "completed").unwrap_or(false)
            && s.state == VoiceState::FollowUp
    })
    .await;
    assert_eq!(status.turn_count, 1);
    assert!(status.followup_remaining_ms.unwrap_or(0) > 0);
    handle.shutdown().await;
}

#[tokio::test]
async fn settings_patch_updates_voice_profile_and_performance_profile() {
    // Testart: Simulation (Mock-Provider, kein Audio).
    let dir = tempfile::tempdir().unwrap();
    let cfg = base_mock_config(dir.path());
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let sink: Arc<dyn AudioSink> = Arc::new(FileSink::new(false));
    let handle = spawn_mock(cfg, input, sink, Arc::new(MockStt::new("Status bitte")));

    handle
        .update_settings(SettingsPatch {
            voice_profile: Some("kerstin".to_string()),
            performance_profile: Some("gaming".to_string()),
            ..SettingsPatch::default()
        })
        .await
        .unwrap();
    let status = wait_status(&handle, Duration::from_secs(2), |s| {
        s.settings.voice_profile == "kerstin" && s.settings.performance_profile == "gaming"
    })
    .await;
    assert_eq!(status.settings.persisted.voice_profile.as_deref(), Some("kerstin"));
    assert_eq!(status.settings.persisted.performance_profile.as_deref(), Some("gaming"));
    let file = dir.path().join("voice-settings.json");
    assert!(file.is_file());
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("kerstin"));
    assert!(text.contains("gaming"));

    // Invalid values are rejected by the patch validator.
    let bad = SettingsPatch {
        performance_profile: Some("turbo".to_string()),
        ..SettingsPatch::default()
    };
    assert!(bad.validate().is_err());
    let bad_voice = SettingsPatch {
        voice_profile: Some("unbekannt".to_string()),
        ..SettingsPatch::default()
    };
    assert!(bad_voice.validate().is_err());
    handle.shutdown().await;
}

#[tokio::test]
async fn barge_in_reports_latency_and_cancels_speaking() {
    // Testart: Simulation (realtime NullSink, Mock-STT/TTS, synthetische Frames).
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = base_mock_config(dir.path());
    cfg.voice.hands_free = true;
    cfg.voice.barge_in = true;
    cfg.voice.barge_guard_ms = 0;
    cfg.vad.barge_in_min_ms = 240;
    cfg.voice.echo_mode = "headset".to_string();
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let sink: Arc<dyn AudioSink> = Arc::new(ferrum_voice::audio_io::NullSink::new(true));
    let input_trait: Arc<dyn InputControl> = input.clone();
    let handle = spawn_engine(
        cfg,
        EngineDeps {
            stt: Arc::new(MockStt::new("Status bitte")),
            tts: Arc::new(MockTts::new(30.0)),
            brain: Arc::new(LongBrain),
            sink,
            input: input_trait,
            wake: None,
            voice_id: None,
        },
    );
    let mut rx = handle.subscribe();
    wait_status(&handle, Duration::from_secs(1), |s| s.capturing).await;
    for frame in tone_frames(12) {
        handle.audio_tx().send(frame).await.unwrap();
    }
    for frame in silence_frames(18) {
        handle.audio_tx().send(frame).await.unwrap();
    }
    assert!(handle.wait_for_state(VoiceState::Speaking, Duration::from_secs(3)).await);
    let started = Instant::now();
    // Pace frames at 30 ms like a real 16-kHz capture stream so the latency
    // reflects the actual barge-in detection window, not busy-queue time.
    // barge_in_min_ms of accepted evidence plus six frames: depending on the tone
    // phase the echo stage rejects one to three onset frames as playback echo.
    let user_frames = 240 / 30 + 6;
    for (idx, frame) in tone_frames(user_frames).into_iter().enumerate() {
        handle.audio_tx().send(frame).await.unwrap();
        if idx < user_frames - 1 {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }
    let mut detected_latency = None;
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(80), rx.recv()).await {
            Ok(Ok(ev)) if ev.kind == "voice.barge_in" && ev.data["phase"] == "detected" => {
                detected_latency = ev.data["latencyMs"].as_f64();
                break;
            }
            Ok(Ok(_)) => continue,
            _ => break,
        }
    }
    let latency_ms = detected_latency.expect("voice.barge_in detected mit latencyMs fehlt");
    let wall_ms = started.elapsed().as_secs_f64() * 1000.0;
    println!("BARGE_IN_LATENCY latencyMs={latency_ms:.1} wallMs={wall_ms:.1}");
    assert!(latency_ms >= 180.0, "Barge-in-Latenz unerwartet klein: {latency_ms}");
    assert!(latency_ms < 900.0, "Barge-in-Latenz zu hoch: {latency_ms}");
    assert!(wall_ms < 1500.0, "Barge-in bis Event dauerte zu lange: {wall_ms}");
    let status = wait_status(&handle, Duration::from_secs(2), |s| {
        s.recent_metrics.first().map(|m| m.error.as_deref() == Some("barge_in")).unwrap_or(false)
    })
    .await;
    assert_eq!(status.recent_metrics[0].outcome, "cancelled");
    handle.shutdown().await;
}

#[tokio::test]
async fn post_speech_guard_blocks_echo_tail_then_accepts_followup() {
    // Testart: Simulation (Live-Mikrofon-Flag, synthetische Frames, Follow-up).
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = base_mock_config(dir.path());
    cfg.voice.hands_free = true;
    cfg.voice.post_speech_guard_ms = 500;
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let sink: Arc<dyn AudioSink> = Arc::new(FileSink::new(false));
    let handle = spawn_mock(
        cfg,
        input,
        sink,
        Arc::new(MockStt::with_replies(
            vec!["Status bitte".to_string(), "Und die Temperatur?".to_string()],
            "Status bitte",
            0,
        )),
    );
    wait_status(&handle, Duration::from_secs(1), |s| s.capturing).await;
    for frame in tone_frames(12) {
        handle.audio_tx().send(frame).await.unwrap();
    }
    for frame in silence_frames(18) {
        handle.audio_tx().send(frame).await.unwrap();
    }
    wait_status(&handle, Duration::from_secs(5), |s| {
        s.last_metrics.as_ref().map(|m| m.outcome == "completed").unwrap_or(false)
            && s.state == VoiceState::FollowUp
    })
    .await;
    // Echo tail right after playback must be ignored.
    for frame in tone_frames(8) {
        handle.audio_tx().send(frame).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(120)).await;
    let during = handle.status();
    assert_eq!(during.turn_count, 1, "Nachhall darf keinen neuen Turn starten");
    assert_eq!(during.state, VoiceState::FollowUp);
    // After the guard window a real follow-up is accepted without wake word.
    tokio::time::sleep(Duration::from_millis(500)).await;
    for frame in tone_frames(12) {
        handle.audio_tx().send(frame).await.unwrap();
    }
    for frame in silence_frames(18) {
        handle.audio_tx().send(frame).await.unwrap();
    }
    let after = wait_status(&handle, Duration::from_secs(5), |s| s.turn_count == 2).await;
    assert_eq!(after.turn_count, 2);
    handle.shutdown().await;
}

#[tokio::test]
async fn long_conversation_six_turns_stays_stable() {
    // Testart: Simulation (Mock-Provider, synthetische Frames, FileSink).
    let dir = tempfile::tempdir().unwrap();
    let cfg = base_mock_config(dir.path());
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let sink: Arc<dyn AudioSink> = Arc::new(FileSink::new(false));
    let replies = vec![
        "Status bitte",
        "Und die Temperatur?",
        "Wie hoch ist die GPU-Last?",
        "Wie viel VRAM ist frei?",
        "Wie viele Bilder pro Sekunde?",
        "Alles klar",
    ];
    let handle = spawn_mock(
        cfg,
        input,
        sink,
        Arc::new(MockStt::with_replies(
            replies.iter().map(|s| s.to_string()).collect(),
            "Status bitte",
            0,
        )),
    );
    for turn in 1..=6u64 {
        run_ptt(&handle).await;
        let status = wait_status(&handle, Duration::from_secs(5), |s| {
            s.turn_count == turn
                && s.last_metrics.as_ref().map(|m| m.outcome == "completed").unwrap_or(false)
                && s.state == VoiceState::Idle
        })
        .await;
        assert!(status.recent_metrics.len() >= 1);
        assert!(status.last_metrics.unwrap().ttfa_ms.is_some());
    }
    assert_eq!(handle.status().turn_count, 6);
    handle.shutdown().await;
}
