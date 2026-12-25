//! V05B-HF02 integration tests for acoustic echo suppression and barge-in.
//!
//! Testart: Simulation der echten Engine-Pipeline mit synthetischem
//! akustischem Echopfad (Mock-TTS-Ausgabe der Engine wird verzoegert und
//! gedaempft als Mikrofon-Frames eingespeist). Kein echter Lautsprecher-,
//! Mikrofon- oder Sprach-Hoertest.
//! Die Vorher-Reproduktion auf Commit ee28f49 liegt in repro-before.json.

use async_trait::async_trait;
use ferrum_voice::audio::resample_linear;
use ferrum_voice::audio_io::{AudioSink, InputControl, ManualInput, NullSink, OutputInfo, PlaybackOutcome};
use ferrum_voice::config::EngineConfig;
use ferrum_voice::engine::{spawn_engine, EngineDeps, EngineHandle, EngineStatus, VoiceState};
use ferrum_voice::error::VoiceResult;
use ferrum_voice::providers::mock::{MockStt, MockTts};
use ferrum_voice::providers::{BrainAdapter, BrainChunk, BrainRequest, ProviderInfo};
use serde_json::json;
use std::f32::consts::PI;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

struct LongBrain;

#[async_trait]
impl BrainAdapter for LongBrain {
    fn info(&self) -> ProviderInfo {
        ProviderInfo::mock("brain", "scripted-hf02-long")
    }

    async fn respond(&self, _request: BrainRequest, tx: tokio::sync::mpsc::Sender<BrainChunk>) -> VoiceResult<()> {
        let _ = tx
            .send(BrainChunk::Delta(
                "Dies ist eine lange Antwort fuer den Echo Test. Sie enthaelt mehrere Saetze und dauert einige Sekunden. Bitte nicht durch die eigene Stimme unterbrechen. Der Echo Pfad wird gemessen."
                    .to_string(),
            ))
            .await;
        let _ = tx.send(BrainChunk::Done { meta: None }).await;
        Ok(())
    }
}

/// Real-time null sink that records the playback PCM exactly as handed to the
/// output stage, so the test can derive an acoustic echo path from it.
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

fn tone_frame(amp: f32) -> Vec<f32> {
    (0..480)
        .map(|i| (2.0 * PI * 220.0 * i as f32 / 16_000.0).sin() * amp)
        .collect()
}

fn tone_frames(n: usize) -> Vec<Vec<f32>> {
    vec![tone_frame(0.35); n]
}

/// Synthetic near-end voice: uncorrelated with the TTS echo spectrum (voiced
/// 330 Hz carrier plus harmonics, amplitude-modulated like syllables).
fn continuous_tone_frame(idx: usize, amp: f32) -> Vec<f32> {
    (0..480)
        .map(|i| {
            let n = (idx * 480 + i) as f32;
            let t = n / 16_000.0;
            let carrier = (2.0 * PI * 330.0 * t).sin() + 0.35 * (2.0 * PI * 660.0 * t).sin() + 0.15 * (2.0 * PI * 990.0 * t).sin();
            let envelope = 0.75 + 0.25 * (2.0 * PI * 4.0 * t).sin();
            carrier * envelope * amp
        })
        .collect()
}

fn silence_frames(n: usize) -> Vec<Vec<f32>> {
    vec![vec![0.0; 480]; n]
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
    cfg.voice.post_speech_guard_ms = 0;
    cfg.vad.barge_in_min_ms = 180;
    cfg.tts.min_chunk_chars = 8;
    cfg.brain.provider = "mock".to_string();
    cfg.stt.provider = "mock".to_string();
    cfg.tts.provider = "mock".to_string();
    cfg
}

async fn start_speaking(
    cfg: EngineConfig,
) -> (
    EngineHandle,
    Arc<Mutex<Vec<f32>>>,
    Arc<AtomicU32>,
    broadcast::Receiver<ferrum_voice::engine::VoiceEvent>,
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
    let handle = spawn_engine(
        cfg,
        EngineDeps {
            stt: Arc::new(MockStt::new("Status bitte")),
            tts: Arc::new(MockTts::new(45.0)),
            brain: Arc::new(LongBrain),
            sink,
            input: input_trait,
            wake: None,
            voice_id: None,
        },
    );
    let rx = handle.subscribe();
    wait_status(&handle, Duration::from_secs(1), |s| s.capturing).await;
    for frame in tone_frames(12) {
        handle.audio_tx().send(frame).await.unwrap();
    }
    for frame in silence_frames(18) {
        handle.audio_tx().send(frame).await.unwrap();
    }
    assert!(handle.wait_for_state(VoiceState::Speaking, Duration::from_secs(3)).await);
    // Give the output stage time to record the first segment.
    tokio::time::sleep(Duration::from_millis(30)).await;
    (handle, recorded, sample_rate, rx)
}

fn write_evidence(name: &str, value: serde_json::Value) {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("ergebnisse")
        .join("v05b")
        .join("hf02");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(name);
    let _ = std::fs::write(path, serde_json::to_string_pretty(&value).unwrap());
}

fn echo_frame_fn<'a>(
    echo_full: &'a [f32],
    pos: &'a mut usize,
) -> impl FnMut() -> Vec<f32> + 'a {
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

/// Post-fix regression: playback echo alone (60 ms delay, -12 dB echo path)
/// must not trigger barge-in or cancel the turn, and AEC3 must measurably
/// suppress the echo.
#[tokio::test]
async fn echo_only_playback_does_not_trigger_barge_in() {
    let cfg = base_config();
    let (handle, recorded, sample_rate, mut rx) = start_speaking(cfg).await;
    let sr = sample_rate.load(Ordering::SeqCst).max(1);
    let playback = recorded.lock().unwrap().clone();
    assert!(!playback.is_empty(), "TTS-Ausgabe wurde nicht aufgezeichnet");
    let echo_full = resample_linear(&playback, sr, 16_000);
    let gain = 10.0_f32.powf(-12.0 / 20.0);
    let mut detected = false;
    let mut latency_ms = None;
    let mut cancelled_turn = false;
    let mut echo_frames_sent = 0u32;
    let start = Instant::now();
    // 60 ms acoustic/output delay = 2 frames silence.
    for frame in silence_frames(2) {
        handle.audio_tx().send(frame).await.unwrap();
    }
    let mut pos = 0usize;
    for _ in 0..95 {
        let mut frame = echo_frame_fn(&echo_full, &mut pos)();
        for sample in frame.iter_mut() {
            *sample *= gain;
        }
        handle.audio_tx().send(frame).await.unwrap();
        echo_frames_sent += 1;
        tokio::time::sleep(Duration::from_millis(30)).await;
        while let Ok(ev) = rx.try_recv() {
            if ev.kind == "voice.barge_in" && ev.data["phase"] == "detected" {
                detected = true;
                latency_ms = ev.data["latencyMs"].as_f64().or_else(|| Some(start.elapsed().as_secs_f64() * 1000.0));
            }
            if ev.kind == "voice.turn" && ev.data["phase"] == "cancelled" {
                cancelled_turn = true;
            }
        }
        if detected || cancelled_turn || handle.status().state != VoiceState::Speaking {
            break;
        }
    }
    let status = handle.refresh_status().await;
    let evidence = json!({
        "stage": "after-fix",
        "test": "echo_only_playback",
        "echo_mode": "headset",
        "echo_path_delay_ms": 60,
        "echo_path_attenuation_db": -12.0,
        "echo_frames_sent": echo_frames_sent,
        "barge_in_detected": detected,
        "turn_cancelled": cancelled_turn,
        "state_after": status.state,
        "barge_in_latency_ms": latency_ms,
        "echo_status": status.echo,
        "note": "Synthetischer akustischer Echopfad aus der Mock-TTS-Ausgabe der Engine-Pipeline; kein Lautsprecher-/Sprach-Hoertest."
    });
    write_evidence("after-echo-only.json", evidence);
    handle.shutdown().await;
    assert!(!detected, "Echo allein hat Barge-in ausgeloest (Fehlunterbrechung)");
    assert!(!cancelled_turn, "Echo allein hat den laufenden Turn abgebrochen");
    assert_eq!(status.state, VoiceState::Speaking, "Turn muss nach Echo-Wiedergabe weiterlaufen");
    assert!(
        status.echo.measured_suppression_db > 6.0,
        "AEC-Unterdrueckung zu gering: {:.2} dB",
        status.echo.measured_suppression_db
    );
    assert!(status.echo.processed_frames >= 90, "AEC hat nicht alle Frames verarbeitet");
}

/// Genuine user speech during echo playback must still interrupt naturally
/// and the new command must reach the listening buffer.
#[tokio::test]
async fn real_user_speech_still_barges_in_over_echo() {
    // Silence longer than the post-barge-in endpoint, so the command can end.
    let endpoint_frames = base_config().vad.barge_endpoint_ms as usize / 30 + 2;
    let cfg = base_config();
    let (handle, recorded, sample_rate, mut rx) = start_speaking(cfg).await;
    let sr = sample_rate.load(Ordering::SeqCst).max(1);
    let playback = recorded.lock().unwrap().clone();
    let echo_full = resample_linear(&playback, sr, 16_000);
    let gain = 10.0_f32.powf(-12.0 / 20.0);
    for frame in silence_frames(2) {
        handle.audio_tx().send(frame).await.unwrap();
    }
    let mut pos = 0usize;
    // Warm up the AEC with echo-only playback (60 frames = 1.8 s).
    for _ in 0..60 {
        let mut frame = echo_frame_fn(&echo_full, &mut pos)();
        for sample in frame.iter_mut() {
            *sample *= gain;
        }
        handle.audio_tx().send(frame).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let before = handle.refresh_status().await;
    assert_eq!(before.state, VoiceState::Speaking, "Echo allein darf vor der Nutzerrede nicht unterbrechen");
    let user_start = Instant::now();
    let mut detected_ms = None;
    let mut sent = 0usize;
    for idx in 0..12 {
        let mut echo = echo_frame_fn(&echo_full, &mut pos)();
        for sample in echo.iter_mut() {
            *sample *= gain;
        }
        let user = continuous_tone_frame(idx, 0.35);
        let mixed: Vec<f32> = echo.iter().zip(user.iter()).map(|(e, u)| e + u).collect();
        handle.audio_tx().send(mixed).await.unwrap();
        sent = idx + 1;
        tokio::time::sleep(Duration::from_millis(30)).await;
        while let Ok(ev) = rx.try_recv() {
            if ev.kind == "voice.barge_in" && ev.data["phase"] == "detected" {
                detected_ms = Some(
                    ev.data["latencyMs"]
                        .as_f64()
                        .unwrap_or(user_start.elapsed().as_secs_f64() * 1000.0),
                );
            }
        }
        if detected_ms.is_some() {
            break;
        }
    }
    let detected = detected_ms;
    // Continue the user's new utterance (raw pre-roll + following frames) and
    // end it with silence, so the barge-in command starts a new turn.
    let mut new_turn = false;
    if detected.is_some() {
        for idx in sent..(sent + 8) {
            let user = continuous_tone_frame(idx, 0.35);
            handle.audio_tx().send(user).await.unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        for frame in silence_frames(endpoint_frames) {
            handle.audio_tx().send(frame).await.unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        let deadline = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < deadline {
            let st = handle.status();
            if st.turn_count >= 2 {
                new_turn = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    tokio::time::sleep(Duration::from_millis(60)).await;
    let after = handle.refresh_status().await;
    let evidence = json!({
        "stage": "after-fix",
        "test": "real_user_speech_over_echo",
        "echo_mode": "headset",
        "echo_path_delay_ms": 60,
        "echo_path_attenuation_db": -12.0,
        "warmup_frames": 60,
        "barge_in_detected": detected.is_some(),
        "barge_in_latency_ms": detected,
        "new_turn_started_from_barge_in": new_turn,
        "state_after": after.state,
        "turn_count": after.turn_count,
        "echo_status": after.echo,
        "note": "Echo-Warmlauf plus synthetische Nutzerstimme auf demselben Mikrofonpfad; STT ist Mock."
    });
    write_evidence("after-speech-over-echo.json", evidence);
    handle.shutdown().await;
    assert!(detected.is_some(), "Echte Nutzerrede wurde ueber dem Echo nicht erkannt");
    assert!(
        detected.unwrap() <= 800.0,
        "Barge-in-Latenz zu hoch: {:?} ms",
        detected
    );
    assert!(new_turn, "Barge-in-Befehl wurde nicht an die Sprachpipeline weitergegeben");
    assert!(after.echo.accepted_barge_ins >= 1);
}

/// Optional half-duplex fallback: barge-in is blocked during TTS, but the
/// explicit Stopp/Interrupt command still works immediately.
#[tokio::test]
async fn half_duplex_blocks_barge_in_but_explicit_interrupt_works() {
    let mut cfg = base_config();
    cfg.voice.echo_half_duplex = true;
    let (handle, recorded, sample_rate, mut rx) = start_speaking(cfg).await;
    let sr = sample_rate.load(Ordering::SeqCst).max(1);
    let playback = recorded.lock().unwrap().clone();
    let echo_full = resample_linear(&playback, sr, 16_000);
    let gain = 10.0_f32.powf(-12.0 / 20.0);
    for frame in silence_frames(2) {
        handle.audio_tx().send(frame).await.unwrap();
    }
    let mut pos = 0usize;
    for _ in 0..30 {
        let mut frame = echo_frame_fn(&echo_full, &mut pos)();
        for sample in frame.iter_mut() {
            *sample *= gain;
        }
        handle.audio_tx().send(frame).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let mut detected = false;
    for idx in 0..12 {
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
    }
    let during = handle.refresh_status().await;
    assert!(!detected, "Halbduplex-Fallback darf Barge-in waehrend TTS nicht zulassen");
    assert_eq!(during.state, VoiceState::Speaking);
    assert!(during.echo.half_duplex);
    assert!(during.echo.half_duplex_engaged);
    assert!(during.echo.rejected_barge_ins >= 1, "Halbduplex-Blockade muss gezaehlt werden");
    let stop_start = Instant::now();
    handle.interrupt().await.unwrap();
    let deadline = Instant::now() + Duration::from_millis(600);
    let mut stopped = false;
    while Instant::now() < deadline {
        let st = handle.status();
        if st.state != VoiceState::Speaking {
            stopped = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let stop_latency_ms = stop_start.elapsed().as_secs_f64() * 1000.0;
    let after = handle.refresh_status().await;
    let evidence = json!({
        "stage": "after-fix",
        "test": "half_duplex_fallback",
        "barge_in_detected": detected,
        "state_during": during.state,
        "half_duplex_engaged": during.echo.half_duplex_engaged,
        "rejected_barge_ins": during.echo.rejected_barge_ins,
        "explicit_interrupt_stopped_speaking": stopped,
        "explicit_interrupt_latency_ms": stop_latency_ms,
        "state_after": after.state,
        "echo_status": after.echo,
        "note": "Halbduplex blockiert Barge-in; expliziter /v1/voice/interrupt bleibt funktionsfaehig."
    });
    write_evidence("after-half-duplex.json", evidence);
    handle.shutdown().await;
    assert!(stopped, "Expliziter Interrupt im Halbduplex-Modus hat nicht gestoppt");
}

/// Live-Fix regression: in a loudspeaker/camera-microphone setup the acoustic
/// echo picked up by the mic can be louder than the electronic render reference
/// (positive coupling gain). AEC3 still cancels it, so raw level alone must not
/// trigger barge-in; only the cleaned residual counts.
#[tokio::test]
async fn speaker_echo_louder_than_reference_does_not_barge_in() {
    let mut cfg = base_config();
    cfg.voice.echo_mode = "speaker".to_string();
    cfg.voice.echo_guard_db = -30.0;
    let (handle, recorded, sample_rate, mut rx) = start_speaking(cfg).await;
    let sr = sample_rate.load(Ordering::SeqCst).max(1);
    let playback = recorded.lock().unwrap().clone();
    let echo_full = resample_linear(&playback, sr, 16_000);
    // +9 dB acoustic coupling: raw echo is clearly louder than the reference.
    let gain = 10.0_f32.powf(9.0 / 20.0);
    for frame in silence_frames(2) {
        handle.audio_tx().send(frame).await.unwrap();
    }
    let mut pos = 0usize;
    let mut detected = false;
    let mut cancelled_turn = false;
    let start = Instant::now();
    for _ in 0..70 {
        let mut frame = echo_frame_fn(&echo_full, &mut pos)();
        for sample in frame.iter_mut() {
            *sample = (*sample * gain).clamp(-1.0, 1.0);
        }
        handle.audio_tx().send(frame).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        while let Ok(ev) = rx.try_recv() {
            if ev.kind == "voice.barge_in" && ev.data["phase"] == "detected" {
                detected = true;
            }
            if ev.kind == "voice.turn" && ev.data["phase"] == "cancelled" {
                cancelled_turn = true;
            }
        }
        if detected || cancelled_turn || handle.status().state != VoiceState::Speaking {
            break;
        }
    }
    let status = handle.refresh_status().await;
    write_evidence(
        "after-speaker-loud-echo.json",
        json!({
            "stage": "after-fix",
            "test": "speaker_echo_louder_than_reference",
            "echo_mode": "speaker",
            "acoustic_coupling_db": 9.0,
            "echo_path_delay_ms": 60,
            "barge_in_detected": detected,
            "turn_cancelled": cancelled_turn,
            "state_after": status.state,
            "elapsed_ms": round_ms(start.elapsed().as_secs_f64() * 1000.0),
            "echo_status": status.echo,
            "note": "Synthetischer Lautsprecher-Echopfad mit positivem Kopplungsgewinn (+9 dB); Raw-Pegel ueber Referenz, kein Mikrofon-Hoertest."
        }),
    );
    handle.shutdown().await;
    assert!(!detected, "Lautes Echo ueber Referenz hat Barge-in ausgeloest");
    assert!(!cancelled_turn, "Lautes Echo hat den Turn abgebrochen");
    assert_eq!(status.state, VoiceState::Speaking);
    assert!(
        status.echo.measured_suppression_db > 6.0,
        "AEC-Unterdrueckung bei lautem Echo zu gering: {:.2} dB",
        status.echo.measured_suppression_db
    );
}

fn round_ms(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// Speaker mode has no raw-only fallback; genuine near-end speech must still
/// pass AEC3 and barge in (guard -30 dBFS, echo path -12 dB / 60 ms).
#[tokio::test]
async fn speaker_real_user_speech_still_barges_in_over_echo() {
    let mut cfg = base_config();
    cfg.voice.echo_mode = "speaker".to_string();
    cfg.voice.echo_guard_db = -30.0;
    let (handle, recorded, sample_rate, mut rx) = start_speaking(cfg).await;
    let sr = sample_rate.load(Ordering::SeqCst).max(1);
    let playback = recorded.lock().unwrap().clone();
    let echo_full = resample_linear(&playback, sr, 16_000);
    let gain = 10.0_f32.powf(-12.0 / 20.0);
    for frame in silence_frames(2) {
        handle.audio_tx().send(frame).await.unwrap();
    }
    let mut pos = 0usize;
    for _ in 0..60 {
        let mut frame = echo_frame_fn(&echo_full, &mut pos)();
        for sample in frame.iter_mut() {
            *sample *= gain;
        }
        handle.audio_tx().send(frame).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let before = handle.refresh_status().await;
    assert_eq!(before.state, VoiceState::Speaking, "Echo allein darf vor der Nutzerrede nicht unterbrechen");
    let user_start = Instant::now();
    let mut detected_ms = None;
    // Simulated real-time stream: keep feeding near-end speech up to the 800 ms
    // acceptance bound instead of a fixed 12 frames (baseline test flaked when
    // scheduler jitter delayed frame handling; the latency assertion is unchanged).
    for idx in 0..26 {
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
                detected_ms = Some(
                    ev.data["latencyMs"]
                        .as_f64()
                        .unwrap_or(user_start.elapsed().as_secs_f64() * 1000.0),
                );
            }
        }
        if detected_ms.is_some() {
            break;
        }
    }
    let after = handle.refresh_status().await;
    write_evidence(
        "after-speaker-speech-over-echo.json",
        json!({
            "stage": "after-fix",
            "test": "speaker_real_user_speech_over_echo",
            "echo_mode": "speaker",
            "echo_path_delay_ms": 60,
            "echo_path_attenuation_db": -12.0,
            "echo_guard_db": -30.0,
            "barge_in_detected": detected_ms.is_some(),
            "barge_in_latency_ms": detected_ms,
            "state_after": after.state,
            "accepted_barge_ins": after.echo.accepted_barge_ins,
            "echo_status": after.echo,
            "note": "Speaker-Modus mit synthetischer Nutzerstimme ueber Echo; kein Mikrofon-Hoertest."
        }),
    );
    handle.shutdown().await;
    assert!(detected_ms.is_some(), "Echte Nutzerrede im Speaker-Modus wurde ueber dem Echo nicht erkannt");
    assert!(detected_ms.unwrap() <= 800.0, "Speaker-Barge-in-Latenz zu hoch: {:?} ms", detected_ms);
    assert!(after.echo.accepted_barge_ins >= 1);
}
