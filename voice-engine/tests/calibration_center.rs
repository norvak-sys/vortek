//! V06C-EARLY integration tests: calibration wizard, LLM-independent acoustic
//! test, HTTP surface and persistence (in a temp calibration dir only).
//!
//! Test type: simulation with MockTts/MockStt/NullSink/ManualInput. No real
//! microphone, speaker, GPU or LLM is used; no brain is called in the acoustic
//! test path (asserted via a panicking brain).

use async_trait::async_trait;
use ferrum_voice::audio_io::{AudioSink, InputControl, ManualInput, NullSink};
use ferrum_voice::config::EngineConfig;
use ferrum_voice::engine::{spawn_engine, EngineDeps, EngineHandle, EngineStatus};
use ferrum_voice::error::VoiceResult;
use ferrum_voice::providers::mock::{MockStt, MockTts};
use ferrum_voice::providers::{BrainAdapter, BrainChunk, BrainRequest, ProviderInfo};
use ferrum_voice::server::start_http_server;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::Sender;

/// Panics if the calibration/acoustic path ever contacts an LLM. Only the
/// post-apply normal-turn check in the wizard test temporarily allows it.
static FORBID_LLM: AtomicBool = AtomicBool::new(true);

struct ForbiddenBrain;

#[async_trait]
impl BrainAdapter for ForbiddenBrain {
    fn info(&self) -> ProviderInfo {
        ProviderInfo::mock("brain", "forbidden-in-calibration")
    }

    async fn respond(&self, _request: BrainRequest, tx: Sender<BrainChunk>) -> VoiceResult<()> {
        if FORBID_LLM.load(Ordering::SeqCst) {
            panic!("Kalibrierung/Akustiktest darf niemals das LLM aufrufen");
        }
        let _ = tx.send(BrainChunk::Delta("ok".to_string())).await;
        let _ = tx.send(BrainChunk::Done { meta: None }).await;
        Ok(())
    }
}

fn temp_calib_dir() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!(
            "ferrum-calib-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("FERRUM_CALIBRATION_DIR", &dir);
        dir
    })
}

fn base_config() -> EngineConfig {
    let mut cfg = EngineConfig::default();
    cfg.voice.hands_free = true;
    cfg.voice.wake_word = false;
    cfg.voice.echo_mode = "headset".to_string();
    cfg.voice.echo_cancellation = true;
    cfg.voice.barge_in = true;
    cfg.voice.barge_in_vad = true;
    cfg.voice.barge_guard_ms = 0;
    cfg.voice.post_speech_guard_ms = 400;
    cfg.vad.barge_in_min_ms = 180;
    cfg.vad.barge_gap_ms = 150;
    cfg.vad.barge_window_ms = 350;
    cfg.vad.barge_endpoint_ms = 600;
    cfg.brain.provider = "mock".to_string();
    cfg.stt.provider = "mock".to_string();
    cfg.tts.provider = "mock".to_string();
    cfg
}

fn spawn_test_engine(cfg: EngineConfig, realtime_sink: bool) -> (EngineHandle, tokio::sync::broadcast::Receiver<ferrum_voice::engine::VoiceEvent>) {
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let input_trait: Arc<dyn InputControl> = input.clone();
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(realtime_sink));
    let handle = spawn_engine(
        cfg,
        EngineDeps {
            stt: Arc::new(MockStt::new("Status bitte")),
            tts: Arc::new(MockTts::new(45.0)),
            brain: Arc::new(ForbiddenBrain),
            sink,
            input: input_trait,
            wake: None,
            voice_id: None,
        },
    );
    let rx = handle.subscribe();
    (handle, rx)
}

fn quiet_frame(seed: &mut u64) -> Vec<f32> {
    let mut out = Vec::with_capacity(480);
    for _ in 0..480 {
        *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let v = ((*seed >> 33) as f32 / (u32::MAX as f32 / 2.0)) - 1.0;
        out.push(v * 0.0007);
    }
    out
}

fn tone_frame(amp: f32, freq: f32) -> Vec<f32> {
    (0..480)
        .map(|i| (2.0 * std::f32::consts::PI * freq * i as f32 / 16_000.0).sin() * amp)
        .collect()
}

/// Syllable-like bursts: 6 bursts of 110 ms tone + 70 ms gap, longer tail gap.
fn syllable_frame_samples(amp: f32, freq: f32, bursts: usize, tail_ms: usize) -> Vec<f32> {
    let mut out = Vec::new();
    for b in 0..bursts {
        let f = freq + b as f32 * 25.0;
        for i in 0..(16_000 * 110 / 1000) {
            out.push((2.0 * std::f32::consts::PI * f * i as f32 / 16_000.0).sin() * amp);
        }
        let gap = if b + 1 < bursts { 70 } else { tail_ms };
        out.extend(std::iter::repeat(0.0).take(16_000 * gap / 1000));
    }
    out
}

async fn wait_status<F: Fn(&EngineStatus) -> bool>(handle: &EngineHandle, timeout: Duration, predicate: F) -> EngineStatus {
    let deadline = Instant::now() + timeout;
    loop {
        let status = handle.status();
        if predicate(&status) {
            return status;
        }
        if Instant::now() >= deadline {
            panic!("Timeout beim Warten auf Status: calibration={:#?}", status.calibration);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn send_frames(handle: &EngineHandle, frames: Vec<Vec<f32>>, pause: Duration) {
    let tx = handle.audio_tx();
    for frame in frames {
        if tx.send(frame).await.is_err() {
            break;
        }
        if !pause.is_zero() {
            tokio::time::sleep(pause).await;
        }
    }
}

#[tokio::test]
async fn calibration_wizard_full_flow_persists_opt_in_and_keeps_protection_fields() {
    let dir = temp_calib_dir();
    let _ = std::fs::remove_file(dir.join("calibration.v1.json"));
    let cfg = base_config();
    let (handle, mut rx) = spawn_test_engine(cfg, true);
    wait_status(&handle, Duration::from_secs(2), |s| s.capturing).await;
    let before = handle.status();

    // Consent is mandatory.
    let err = handle.calibration_start(false, false, Some(true)).await.unwrap_err();
    assert_eq!(err.code, "calib_consent_required");

    let v = handle.calibration_start(true, true, Some(true)).await.unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["calibration"]["phase"], "noise_floor");
    assert_eq!(v["calibration"]["aec_active"], true);
    let status = handle.status();
    assert_eq!(status.listen_mode, "calibrate");
    assert!(status.calibration.session_active);
    // SSE event voice.calibration must be emitted.
    let mut saw_calibration_event = false;
    while let Ok(ev) = rx.try_recv() {
        if ev.kind == "voice.calibration" {
            saw_calibration_event = true;
        }
    }
    assert!(saw_calibration_event, "voice.calibration SSE event fehlt");

    // Step 2: noise floor (3 s = 100 frames) — send in small paced batches.
    let mut seed = 7u64;
    let noise: Vec<Vec<f32>> = (0..100).map(|_| quiet_frame(&mut seed)).collect();
    handle.calibration_step("begin").await.unwrap();
    assert!(handle.status().calibration.measuring);
    send_frames(&handle, noise, Duration::from_millis(1)).await;
    wait_status(&handle, Duration::from_secs(5), |s| s.calibration.phase == "speech_level" && !s.calibration.measuring).await;

    // Step 3: speech level (5 s = 167 frames): 100 speech frames.
    let mut speech = Vec::new();
    let tone = tone_frame(0.12, 220.0);
    for i in 0..167 {
        if (35..135).contains(&i) {
            speech.push(tone.clone());
        } else {
            speech.push(quiet_frame(&mut seed));
        }
    }
    handle.calibration_step("begin").await.unwrap();
    send_frames(&handle, speech, Duration::from_millis(1)).await;
    wait_status(&handle, Duration::from_secs(5), |s| s.calibration.phase == "tempo" && !s.calibration.measuring).await;

    // Step 4: tempo (10 s = 335 frames): 300 ms silence + 3 syllables + 200 ms tail.
    let mut tempo_samples: Vec<f32> = Vec::new();
    tempo_samples.extend(std::iter::repeat(0.0).take(16_000 * 300 / 1000));
    for s in 0..3 {
        tempo_samples.extend(syllable_frame_samples(0.12, 220.0 + s as f32 * 25.0, 6, if s < 2 { 600 } else { 0 }));
    }
    tempo_samples.extend(std::iter::repeat(0.0).take(16_000 * 200 / 1000));
    let target = 16_000 * 10 + 800;
    if tempo_samples.len() < target {
        tempo_samples.extend(std::iter::repeat(0.0).take(target - tempo_samples.len()));
    }
    let tempo: Vec<Vec<f32>> = tempo_samples.chunks_exact(480).map(|c| c.to_vec()).collect();
    handle.calibration_step("begin").await.unwrap();
    send_frames(&handle, tempo, Duration::from_millis(1)).await;
    wait_status(&handle, Duration::from_secs(5), |s| s.calibration.phase == "phrase_review" && !s.calibration.measuring).await;

    // Step 5: phrase review -> echo check.
    handle.calibration_step("phrases_ok").await.unwrap();
    let status = handle.status();
    assert_eq!(status.calibration.phase, "echo_check");

    // Step 6: echo probe (real MockTts over realtime null sink). While the
    // probe plays, quiet microphone frames are injected like a real room.
    handle.calibration_step("begin").await.unwrap();
    let probe_deadline = Instant::now() + Duration::from_secs(15);
    let mut probe_seed = 11u64;
    loop {
        let s = handle.status();
        if s.calibration.phase != "echo_check" || !s.calibration.measuring {
            break;
        }
        handle.audio_tx().send(quiet_frame(&mut probe_seed)).await.ok();
        if Instant::now() >= probe_deadline {
            panic!("Echo-Probe lief nicht durch: {:?}", s.calibration.error);
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let status = wait_status(&handle, Duration::from_secs(5), |s| s.calibration.phase == "review").await;
    assert!(status.calibration.proposal.is_some(), "kein Vorschlag: {:?}", status.calibration.error);
    let proposal = status.calibration.proposal.clone().unwrap();
    assert!(proposal.echo.measured);
    assert!(status.calibration.gates.iter().all(|g| g.passed), "gates={:?}", status.calibration.gates);
    assert!(!status.calibration.diff.is_empty());

    // Apply with opt-in persistence into the temp dir.
    let v = handle.calibration_apply("save_opt_in").await.unwrap();
    assert_eq!(v["calibration"]["phase"], "applied");
    let stored = dir.join("calibration.v1.json");
    assert!(stored.is_file(), "Profil wurde nicht gespeichert");
    let last_good = dir.join("calibration.v1.last-good.json");
    assert!(last_good.is_file());
    // No raw audio files are stored anywhere in the calibration dir.
    let entries: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert!(entries.iter().all(|n| !n.ends_with(".wav")), "Rohaufnahmen gefunden: {entries:?}");

    // Applied values changed, protection fields unchanged.
    let after = handle.status();
    assert_eq!(after.vad.barge_window_ms, 350);
    assert_eq!(after.vad.barge_in_min_ms, 180);
    assert_eq!(after.vad.barge_gap_ms, 150);
    assert_eq!(after.vad.barge_endpoint_ms, 600);
    assert_eq!(after.calibration.echo_mode, "headset");
    assert!(after.calibration.aec_active);
    assert_ne!(after.vad.threshold_db, before.vad.threshold_db, "Schwelle wurde nicht uebernommen");
    assert!(!after.calibration.session_active, "Sitzung muss nach Uebernahme ruhen");
    assert_eq!(after.listen_mode, "hands-free");
    // Applied timings are live in config/status and the rebuilt VAD still
    // detects a normal hands-free turn right after "Uebernehmen".
    assert_eq!(after.vad.speech_start_ms, proposal.vad.speech_start_ms);
    assert_eq!(after.vad.speech_end_ms, proposal.vad.speech_end_ms);
    assert_eq!(after.vad.max_speech_ms, proposal.vad.max_speech_ms);
    let turn_before = after.turn_count;
    FORBID_LLM.store(false, Ordering::SeqCst);
    let mut live_speech = Vec::new();
    let live_tone = tone_frame(0.12, 220.0);
    for i in 0..160 {
        if (10..50).contains(&i) {
            live_speech.push(live_tone.clone());
        } else {
            live_speech.push(quiet_frame(&mut seed));
        }
    }
    send_frames(&handle, live_speech, Duration::from_millis(2)).await;
    let turned = wait_status(&handle, Duration::from_secs(10), |s| s.turn_count > turn_before).await;
    assert!(turned.turn_count > turn_before, "Rebuilt VAD erkannte keinen normalen Turn nach Uebernahme");
    wait_status(&handle, Duration::from_secs(10), |s| s.state == ferrum_voice::engine::VoiceState::Idle).await;
    FORBID_LLM.store(true, Ordering::SeqCst);

    // Full reset (confirm required) removes the stored profile and restores defaults.
    let err = handle.calibration_reset("all", false).await.unwrap_err();
    assert_eq!(err.code, "calib_confirm_required");
    let v = handle.calibration_reset("all", true).await.unwrap();
    assert_eq!(v["calibration"]["status"], "default");
    assert!(!stored.exists(), "Profil wurde beim Reset nicht geloescht");
    let restored = handle.status();
    assert!((restored.vad.threshold_db - before.vad.threshold_db).abs() < 0.01);
    assert_eq!(restored.vad.barge_window_ms, 350);
}

#[tokio::test]
async fn acoustic_test_echo_only_no_barge_and_stop_accepted_without_llm() {
    let _ = temp_calib_dir();
    let (handle, _rx) = spawn_test_engine(base_config(), false);
    wait_status(&handle, Duration::from_secs(2), |s| s.capturing).await;

    let status = handle.status();
    assert_eq!(status.calibration.presets.len() >= 6, true);
    assert!(status.calibration.presets.iter().any(|p| p.id == "stopp"));

    // Unknown preset / source are rejected.
    let err = handle.acoustic_start("gibtsnicht", "tts").await.unwrap_err();
    assert_eq!(err.code, "calib_invalid_preset");
    let err = handle.acoustic_start("stopp", "fixture").await.unwrap_err();
    assert_eq!(err.code, "calib_fixture_missing");
    let err = handle.acoustic_start("stopp", "radio").await.unwrap_err();
    assert_eq!(err.code, "calib_invalid_source");

    // 1) echo_only: no barge-in allowed; quiet mic during playback/tail.
    let v = handle.acoustic_start("echo_only", "tts").await.unwrap();
    assert_eq!(v["calibration"]["acoustic"]["active"], true);
    assert_eq!(v["calibration"]["acoustic"]["expected"], "no_barge");
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut seed = 21u64;
    while handle.status().calibration.acoustic.active {
        handle.audio_tx().send(quiet_frame(&mut seed)).await.ok();
        if Instant::now() >= deadline {
            panic!("echo_only Test lief nicht durch: {:?}", handle.status().calibration.acoustic);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let s = handle.status();
    assert_eq!(s.calibration.acoustic.outcome.as_deref(), Some("no_barge"));
    assert_eq!(s.calibration.acoustic.passed, Some(true));
    assert_eq!(s.calibration.acoustic.guard_decision.is_empty(), false, "{:?}", s.calibration.acoustic);
    assert_eq!(s.calibration.acoustic.ended_by.as_deref(), Some("playback_end"));
    assert!(s.calibration.acoustic.run_id.starts_with("acoustic-"), "run_id={}", s.calibration.acoustic.run_id);
    assert!(s.calibration.acoustic.run_id.contains("echo_only"));
    assert!(s.calibration.acoustic.played_ms.is_some(), "TTS-Laenge muss ausgewiesen sein");
    assert_eq!(s.calibration.acoustic.speech_detected, false);
    assert!(s.calibration.acoustic.rejection_reason.as_deref().unwrap_or("").contains("Keine Sprache"));
    let acoustic_json = serde_json::to_value(&s.calibration.acoustic).unwrap();
    for key in [
        "live_raw_dbfs", "live_residual_dbfs", "live_reference_dbfs", "live_reference_active",
        "live_vad_speech", "live_vad_probability", "guard_decision", "run_id", "ended_by",
        "prepare_ms", "window_ms", "played_ms", "speech_detected", "speech_vad_max",
        "speech_peak_raw_dbfs", "last_candidate", "rejection_reason", "final_raw_dbfs",
        "final_residual_dbfs", "final_reference_dbfs", "final_reference_active",
        "final_vad_speech", "final_vad_probability", "final_guard_decision",
        "prepare_ms", "window_ms",
    ] {
        assert!(acoustic_json.get(key).is_some(), "Akustik-Statusfeld fehlt: {key}");
    }
    assert!(acoustic_json["window_ms"].as_u64().unwrap() > 0, "Testfenster muss gemessen sein");
    assert_eq!(s.state, ferrum_voice::engine::VoiceState::Idle);

    // 2) stopp: loud user speech during playback/tail triggers accepted barge-in.
    let v = handle.acoustic_start("stopp", "tts").await.unwrap();
    assert_eq!(v["calibration"]["acoustic"]["expected"], "barge");
    wait_status(&handle, Duration::from_secs(5), |s| {
        s.calibration.acoustic.phase == "listening" || !s.calibration.acoustic.active
    })
    .await;
    let user = tone_frame(0.35, 330.0);
    for _ in 0..12 {
        let _ = handle.audio_tx().send(user.clone()).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        if !handle.status().calibration.acoustic.active {
            break;
        }
    }
    let s = wait_status(&handle, Duration::from_secs(5), |s| !s.calibration.acoustic.active).await;
    assert_eq!(s.calibration.acoustic.outcome.as_deref(), Some("accepted"), "{:?}", s.calibration.acoustic);
    assert_eq!(s.calibration.acoustic.passed, Some(true));
    assert!(!s.calibration.acoustic.guard_decision.is_empty());
    assert!(s.calibration.acoustic.reason.contains("Unterbrechung"));
    assert_eq!(s.calibration.acoustic.ended_by.as_deref(), Some("barge_in"));
    assert!(s.calibration.acoustic.run_id.contains("stopp"));
    let cand = s.calibration.acoustic.last_candidate.as_ref().expect("Sprechversuch muss erhalten bleiben");
    assert!(cand.accepted);
    assert!(s.calibration.acoustic.rejection_reason.is_none());
    assert!(cand.at_ms > 0, "Ereigniszeit des Kandidaten fehlt");
    assert!(s.calibration.acoustic.prepare_ms + s.calibration.acoustic.window_ms <= s.calibration.acoustic.elapsed_ms + 100);

    // 3) Abort is immediate and always possible.
    let _ = handle.acoustic_start("natural", "tts").await.unwrap();
    let v = handle.acoustic_abort().await.unwrap();
    assert_eq!(v["calibration"]["acoustic"]["outcome"], "aborted");
    assert_eq!(v["calibration"]["acoustic"]["active"], false);
    assert_eq!(v["calibration"]["acoustic"]["passed"], Value::Null);

    // Session and acoustic test are mutually exclusive.
    let started = handle.calibration_start(true, false, None).await.unwrap();
    let err = handle.acoustic_start("echo_only", "tts").await.unwrap_err();
    assert_eq!(err.code, "calib_session_active");
    // New adaptive noise status fields exist and the confirmation action is guarded.
    for key in [
        "measure_note", "noise_class", "noise_extended", "noise_warning", "noise_warning_available",
        "noise_p10_dbfs", "noise_p50_dbfs", "noise_p90_dbfs", "signal_integrity",
    ] {
        assert!(started["calibration"].get(key).is_some(), "Kalibrier-Statusfeld fehlt: {key}");
    }
    assert_eq!(started["calibration"]["noise_warning_available"], false);
    assert!(started["calibration"]["signal_integrity"].is_null());
    let err = handle.calibration_step("accept_noise_warning").await.unwrap_err();
    assert_eq!(err.code, "calib_no_noise_warning");
    let err = handle.calibration_step("gibtsnicht").await.unwrap_err();
    assert_eq!(err.code, "calib_invalid_action");
    let _ = handle.calibration_delete_session().await.unwrap();
    assert_eq!(handle.status().calibration.phase, "idle");
}

#[tokio::test]
async fn acoustic_fixture_playback_and_shutdown_abort_active_test() {
    let dir = temp_calib_dir();
    let fx_dir = dir.join("fixtures");
    std::fs::create_dir_all(&fx_dir).unwrap();
    let fx_path = fx_dir.join("echo_only.wav");
    // Precomputed fixture: 0.6 s 220-Hz tone, 16 kHz mono i16.
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 16_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(&fx_path, spec).unwrap();
    for i in 0..9_600 {
        let v = ((2.0 * std::f32::consts::PI * 220.0 * i as f32 / 16_000.0).sin() * 0.2 * 32_767.0) as i16;
        writer.write_sample(v).unwrap();
    }
    writer.finalize().unwrap();

    let (handle, _rx) = spawn_test_engine(base_config(), false);
    wait_status(&handle, Duration::from_secs(2), |s| s.capturing).await;
    let v = handle.acoustic_start("echo_only", "fixture").await.unwrap();
    assert_eq!(v["calibration"]["acoustic"]["source"], "fixture");
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut seed = 31u64;
    while handle.status().calibration.acoustic.active {
        handle.audio_tx().send(quiet_frame(&mut seed)).await.ok();
        if Instant::now() >= deadline {
            panic!("Fixture-Test lief nicht durch: {:?}", handle.status().calibration.acoustic);
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let s = handle.status();
    assert_eq!(s.calibration.acoustic.outcome.as_deref(), Some("no_barge"));
    assert_eq!(s.calibration.acoustic.passed, Some(true));
    assert_eq!(s.calibration.acoustic.source, "fixture");
    let provider = s.calibration.acoustic.provider.clone().unwrap_or_default();
    assert!(provider.contains("fixture") && provider.contains("precomputed"), "provider={provider}");

    // Shutdown during an active acoustic test aborts it cleanly.
    let _ = handle.acoustic_start("natural", "tts").await.unwrap();
    handle.shutdown().await;
    let s = handle.status();
    assert!(!s.calibration.acoustic.active, "Akustiktest lief nach Shutdown weiter: {:?}", s.calibration.acoustic);
    assert_eq!(s.calibration.acoustic.outcome.as_deref(), Some("aborted"));
    let _ = std::fs::remove_file(&fx_path);
}

#[tokio::test]
async fn calibration_http_surface_auth_json_and_status() {
    let _ = temp_calib_dir();
    const TOKEN: &str = "test-token-calibration-123";
    let (engine, _rx) = spawn_test_engine(base_config(), false);
    wait_status(&engine, Duration::from_secs(2), |s| s.capturing).await;
    let server = start_http_server("127.0.0.1:0", engine.clone(), TOKEN.to_string(), vec![])
        .await
        .expect("server start");
    let base = format!("http://{}", server.addr);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // Auth required.
    let r = client.get(format!("{base}/v1/voice/calibration")).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 401);

    // GET status includes additive calibration block.
    let body: Value = client
        .get(format!("{base}/v1/voice/calibration"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["calibration"]["schema"], "vortek.voice.calibration.v1");
    assert_eq!(body["calibration"]["aec_active"], true);
    assert!(body["calibration"]["disclaimer"].as_str().unwrap().contains("keine Authentisierung"));
    let status: Value = client
        .get(format!("{base}/v1/voice/status"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(status.get("calibration").is_some(), "Status enthaelt calibration nicht");
    assert_eq!(status["calibration"]["phase"], "idle");

    // HTTP usability path: standard values, selective apply body and reset.
    let body: Value = client
        .post(format!("{base}/v1/voice/calibration/session"))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({ "consent": true, "save_opt_in": false }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["calibration"]["continue_standard_available"], true);
    let body: Value = client
        .post(format!("{base}/v1/voice/calibration/session/step"))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({ "action": "continue_standard" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["calibration"]["phase"], "review");
    assert_eq!(body["calibration"]["standard_path"], true);
    let r = client
        .post(format!("{base}/v1/voice/calibration/session/apply"))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({ "target": "session_only", "adopt_steps": ["unbekannt"] }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 400);
    let body: Value = client
        .post(format!("{base}/v1/voice/calibration/session/apply"))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({ "target": "session_only", "adopt_steps": [] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["calibration"]["phase"], "applied");
    assert_eq!(body["calibration"]["adopted_steps"].as_array().unwrap().len(), 0);
    let body: Value = client
        .post(format!("{base}/v1/voice/calibration/reset"))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({ "scope": "session", "confirm": false }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["calibration"]["status"], "default");

    // Non-JSON is rejected (415), missing consent is a validation error (400).
    let r = client
        .post(format!("{base}/v1/voice/calibration/session"))
        .bearer_auth(TOKEN)
        .header("content-type", "text/plain")
        .body("consent=true")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 415);
    let r = client
        .post(format!("{base}/v1/voice/calibration/session"))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({ "consent": false, "save_opt_in": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 400);
    let err: Value = r.json().await.unwrap();
    assert_eq!(err["error"]["code"], "calib_consent_required");

    // Start session, step begin, reject second start (409), delete session.
    let body: Value = client
        .post(format!("{base}/v1/voice/calibration/session"))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({ "consent": true, "save_opt_in": false }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["calibration"]["phase"], "noise_floor");
    let r = client
        .post(format!("{base}/v1/voice/calibration/session"))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({ "consent": true, "save_opt_in": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 409);
    let body: Value = client
        .post(format!("{base}/v1/voice/calibration/session/step"))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({ "action": "begin" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["calibration"]["measuring"], true);
    let r = client
        .delete(format!("{base}/v1/voice/calibration/session"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["calibration"]["session_active"], false);

    // Reset without confirmation -> 400; delete profile without confirmation -> 400.
    let r = client
        .post(format!("{base}/v1/voice/calibration/reset"))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({ "scope": "all", "confirm": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 400);
    let r = client
        .delete(format!("{base}/v1/voice/calibration/profile"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 400);
    let err: Value = r.json().await.unwrap();
    assert_eq!(err["error"]["code"], "calib_confirm_required");

    // Acoustic test over HTTP: abort is always possible, unknown preset -> 400.
    let r = client
        .post(format!("{base}/v1/voice/calibration/acoustic-test"))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({ "preset": "nope" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 400);
    let body: Value = client
        .post(format!("{base}/v1/voice/calibration/acoustic-test"))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({ "preset": "echo_only", "source": "tts" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["calibration"]["acoustic"]["active"], true);
    let body: Value = client
        .post(format!("{base}/v1/voice/calibration/acoustic-test/abort"))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["calibration"]["acoustic"]["outcome"], "aborted");
}

#[tokio::test]
async fn calibration_standard_path_uses_unchanged_standard_values_and_can_be_reset() {
    let _ = temp_calib_dir();
    let (handle, _rx) = spawn_test_engine(base_config(), false);
    wait_status(&handle, Duration::from_secs(2), |s| s.capturing).await;
    let before = handle.status();
    let v = handle.calibration_start(true, false, Some(true)).await.unwrap();
    assert_eq!(v["calibration"]["continue_standard_available"], true);
    assert!(!v["calibration"]["summary"].as_array().unwrap().is_empty());
    let v = handle.calibration_step("continue_standard").await.unwrap();
    assert_eq!(v["calibration"]["phase"], "review");
    assert_eq!(v["calibration"]["standard_path"], true);
    let skipped = v["calibration"]["skipped_steps"].as_array().unwrap();
    for step in ["noise_floor", "speech_level", "tempo", "echo_check"] {
        assert!(skipped.iter().any(|s| s == step), "missing skipped {step}: {skipped:?}");
    }
    let proposal = v["calibration"]["proposal"].clone();
    assert_eq!(proposal["vad"]["threshold_db"], before.vad.threshold_db);
    assert_eq!(proposal["vad"]["speech_end_ms"], before.vad.speech_end_ms);
    assert_eq!(proposal["vad"]["pause_ms"], 350);
    assert_eq!(proposal["echo"]["measured"], false);
    let gates = v["calibration"]["gates"].as_array().unwrap();
    assert_eq!(gates.len(), 1);
    assert_eq!(gates[0]["id"], "standard_values");
    assert_eq!(gates[0]["passed"], true);
    let summary = v["calibration"]["summary"].as_array().unwrap();
    assert!(summary.iter().any(|r| r["step"] == "noise_floor" && r["status"] == "skipped"));
    // Applying the standard path keeps all current values unchanged.
    let v = handle.calibration_apply_selected("session_only", Some(vec![])).await.unwrap();
    assert_eq!(v["calibration"]["phase"], "applied");
    assert_eq!(v["calibration"]["adopted_steps"].as_array().unwrap().len(), 0);
    let after = handle.status();
    assert!((after.vad.threshold_db - before.vad.threshold_db).abs() < 0.01);
    assert_eq!(after.vad.speech_end_ms, before.vad.speech_end_ms);
    assert_eq!(after.vad.barge_window_ms, 350);
    // Reset restores the standard and leaves protection fields untouched.
    let v = handle.calibration_reset("session", false).await.unwrap();
    assert_eq!(v["calibration"]["status"], "default");
    let restored = handle.status();
    assert!((restored.vad.threshold_db - before.vad.threshold_db).abs() < 0.01);
    assert_eq!(restored.vad.barge_window_ms, 350);
}

#[tokio::test]
async fn calibration_individual_steps_skip_and_selective_adopt_then_reset() {
    let _ = temp_calib_dir();
    let (handle, _rx) = spawn_test_engine(base_config(), false);
    wait_status(&handle, Duration::from_secs(2), |s| s.capturing).await;
    let before = handle.status();
    handle.calibration_start(true, false, Some(true)).await.unwrap();
    // Skip noise only; measure speech and tempo individually against standard noise floor.
    let v = handle.calibration_step("skip_step").await.unwrap();
    assert_eq!(v["calibration"]["phase"], "speech_level");
    let skipped = v["calibration"]["skipped_steps"].as_array().unwrap();
    assert!(skipped.iter().any(|s| s == "noise_floor"));
    let mut seed = 17u64;
    let tone = tone_frame(0.12, 220.0);
    let mut speech = Vec::new();
    for i in 0..167 {
        if (35..135).contains(&i) { speech.push(tone.clone()); } else { speech.push(quiet_frame(&mut seed)); }
    }
    handle.calibration_step("begin").await.unwrap();
    send_frames(&handle, speech, Duration::from_millis(1)).await;
    wait_status(&handle, Duration::from_secs(5), |s| s.calibration.phase == "tempo" && !s.calibration.measuring).await;
    let mut tempo_samples: Vec<f32> = Vec::new();
    tempo_samples.extend(std::iter::repeat(0.0).take(16_000 * 300 / 1000));
    for s in 0..3 {
        tempo_samples.extend(syllable_frame_samples(0.12, 220.0 + s as f32 * 25.0, 6, if s < 2 { 600 } else { 0 }));
    }
    tempo_samples.extend(std::iter::repeat(0.0).take(16_000 * 200 / 1000));
    let target = 16_000 * 10 + 800;
    if tempo_samples.len() < target { tempo_samples.extend(std::iter::repeat(0.0).take(target - tempo_samples.len())); }
    let tempo: Vec<Vec<f32>> = tempo_samples.chunks_exact(480).map(|c| c.to_vec()).collect();
    handle.calibration_step("begin").await.unwrap();
    send_frames(&handle, tempo, Duration::from_millis(1)).await;
    wait_status(&handle, Duration::from_secs(5), |s| s.calibration.phase == "phrase_review" && !s.calibration.measuring).await;
    // Skip phrases and echo; review stays usable.
    let v = handle.calibration_step("skip_step").await.unwrap();
    assert_eq!(v["calibration"]["phase"], "echo_check");
    let v = handle.calibration_step("skip_step").await.unwrap();
    assert_eq!(v["calibration"]["phase"], "review");
    assert_eq!(v["calibration"]["proposal"]["vad"]["threshold_db"], before.vad.threshold_db);
    let proposal = v["calibration"]["proposal"].clone();
    assert_ne!(proposal["vad"]["speech_end_ms"], before.vad.speech_end_ms);
    // Reopen an individual step and return without repeating other steps.
    let v = handle.calibration_step("reopen_noise_floor").await.unwrap();
    assert_eq!(v["calibration"]["phase"], "noise_floor");
    assert_eq!(v["calibration"]["phase"], "noise_floor");
    let v = handle.calibration_step("continue_standard").await.unwrap();
    assert_eq!(v["calibration"]["phase"], "review");
    // Adopt only tempo; noise and speech stay at standard values.
    let v = handle
        .calibration_apply_selected("session_only", Some(vec!["tempo".to_string()]))
        .await
        .unwrap();
    assert_eq!(v["calibration"]["phase"], "applied");
    assert_eq!(v["calibration"]["adopted_steps"], serde_json::json!(["tempo"]));
    let summary = v["calibration"]["summary"].as_array().unwrap();
    assert!(summary.iter().any(|r| r["step"] == "tempo" && r["status"] == "adopted"));
    assert!(summary.iter().any(|r| r["step"] == "noise_floor" && r["status"] == "skipped"));
    let after = handle.status();
    assert!((after.vad.threshold_db - before.vad.threshold_db).abs() < 0.01);
    assert_eq!(after.vad.speech_end_ms, proposal["vad"]["speech_end_ms"].as_u64().unwrap() as u32);
    assert_eq!(after.vad.barge_window_ms, 350);
    assert!(after.calibration.aec_active);
    // Reset personal session calibration restores the unchanged standard.
    let v = handle.calibration_reset("session", false).await.unwrap();
    assert_eq!(v["calibration"]["status"], "default");
    let restored = handle.status();
    assert_eq!(restored.vad.speech_end_ms, before.vad.speech_end_ms);
    assert!((restored.vad.threshold_db - before.vad.threshold_db).abs() < 0.01);
    assert_eq!(restored.vad.barge_window_ms, 350);
    assert!(restored.calibration.aec_active);
}

