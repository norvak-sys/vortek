//! V06B-HF04 integration tests for natural short barge-in commands.
//!
//! Test type: simulation. A synthetic acoustic echo path is derived from the
//! Mock-TTS output of the engine pipeline (delayed and attenuated). No real
//! speaker, microphone, GPU or STT/TTS model is used.

use async_trait::async_trait;
use ferrum_voice::audio::resample_linear;
use ferrum_voice::audio_io::{AudioSink, FileSink, InputControl, ManualInput, NullSink, OutputInfo, PlaybackOutcome};
use ferrum_voice::config::EngineConfig;
use ferrum_voice::engine::{spawn_engine, EngineDeps, EngineHandle, EngineStatus, VoiceState};
use ferrum_voice::error::VoiceResult;
use ferrum_voice::providers::mock::MockTts;
use ferrum_voice::providers::{BrainAdapter, BrainChunk, BrainRequest, ProviderInfo, SttProvider, SttResult};
use std::collections::VecDeque;
use std::f32::consts::PI;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

struct LongBrain;

#[async_trait]
impl BrainAdapter for LongBrain {
    fn info(&self) -> ProviderInfo {
        ProviderInfo::mock("brain", "scripted-hf04-long")
    }

    async fn respond(&self, _request: BrainRequest, tx: tokio::sync::mpsc::Sender<BrainChunk>) -> VoiceResult<()> {
        let _ = tx
            .send(BrainChunk::Delta(
                "Dies ist eine lange Antwort fuer den HF04 Barge-in Test. Sie enthaelt mehrere Saetze und dauert einige Sekunden. Bitte nicht durch die eigene Stimme unterbrechen."
                    .to_string(),
            ))
            .await;
        let _ = tx.send(BrainChunk::Done { meta: None }).await;
        Ok(())
    }
}

/// Captures the audio passed to STT without starting a model or touching audio devices.
struct RecordingStt {
    buffers: Arc<Mutex<Vec<Vec<f32>>>>,
    replies: Mutex<VecDeque<String>>,
}

impl RecordingStt {
    fn new(buffers: Arc<Mutex<Vec<Vec<f32>>>>, replies: &[&str]) -> Self {
        Self {
            buffers,
            replies: Mutex::new(replies.iter().map(|s| s.to_string()).collect()),
        }
    }
}

#[async_trait]
impl SttProvider for RecordingStt {
    fn info(&self) -> ProviderInfo {
        ProviderInfo::mock("stt", "recording-hf04")
    }

    async fn transcribe(&self, audio: &[f32], sample_rate: u32, _language: &str) -> VoiceResult<SttResult> {
        self.buffers.lock().unwrap().push(audio.to_vec());
        let text = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| "Status bitte".to_string());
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

    async fn play_chunk(&self, pcm: Vec<f32>, sample_rate: u32, cancel: &CancellationToken) -> VoiceResult<PlaybackOutcome> {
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

async fn wait_status<F: Fn(&EngineStatus) -> bool>(handle: &EngineHandle, timeout: Duration, predicate: F) -> EngineStatus {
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
    cfg.voice.wake_followup_ms = 5_000;
    cfg.voice.hands_free = true;
    cfg.voice.wake_word = false;
    cfg.voice.barge_in = true;
    cfg.voice.barge_in_vad = true;
    cfg.voice.echo_mode = "headset".to_string();
    cfg.voice.echo_guard_db = -30.0;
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

/// A naturally spoken short command with an internal closure gap (3 frames
/// speech, 4 frames gap = 120 ms, 3 frames speech = 180 ms evidence) must
/// interrupt over echo within 350 ms, keep the complete phrase in the STT
/// buffer, and finalize with the short barge-in endpoint (600 ms) instead of
/// the long adaptive sentence endpoint (1550 ms).
#[tokio::test]
async fn hf04_natural_short_interruption_over_echo_keeps_phrase_and_ends_fast() {
    let cfg = base_config();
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
    let handle = spawn_engine(
        cfg,
        EngineDeps {
            stt: Arc::new(RecordingStt::new(stt_buffers.clone(), &["Status bitte", "Stopp"])),
            tts: Arc::new(MockTts::new(45.0)),
            brain: Arc::new(LongBrain),
            sink,
            input: input_trait,
            wake: None,
            voice_id: None,
        },
    );
    let mut rx = handle.subscribe();
    wait_status(&handle, Duration::from_secs(1), |s| s.capturing).await;
    for frame in vec![tone_frame(0.35); 12] {
        handle.audio_tx().send(frame).await.unwrap();
    }
    for frame in silence_frames(55) {
        handle.audio_tx().send(frame).await.unwrap();
    }
    assert!(handle.wait_for_state(VoiceState::Speaking, Duration::from_secs(3)).await);
    tokio::time::sleep(Duration::from_millis(30)).await;
    let sr = sample_rate.load(Ordering::SeqCst).max(1);
    let playback = recorded.lock().unwrap().clone();
    assert!(!playback.is_empty(), "TTS-Ausgabe wurde nicht aufgezeichnet");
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
    assert_eq!(handle.status().state, VoiceState::Speaking, "Echo allein darf vor der Nutzerrede nicht unterbrechen");

    // Natural command: speech 90 ms, closure gap 120 ms, speech 90 ms.
    let user_signal: Vec<bool> = [true, true, true, false, false, false, false, true, true, true].to_vec();
    let user_start = Instant::now();
    let user_schedule = tokio::time::Instant::from_std(user_start);
    let mut detected_latency = None;
    let mut detected_at_frame = None;
    for (idx, has_user) in user_signal.iter().copied().enumerate() {
        let mut echo = echo_frame_fn(&echo_full, &mut pos)();
        for sample in echo.iter_mut() {
            *sample *= gain;
        }
        let mut mixed = echo;
        if has_user {
            let user = continuous_tone_frame(idx, 0.35);
            for (m, u) in mixed.iter_mut().zip(user.iter()) {
                *m += *u;
            }
        }
        handle.audio_tx().send(mixed).await.unwrap();
        // Absolute 30-ms schedule (real-time frame cadence; avoids Windows
        // timer-granularity drift skewing the 350-ms window and latency).
        tokio::time::sleep_until(user_schedule + Duration::from_millis(30 * (idx as u64 + 1))).await;
        while let Ok(ev) = rx.try_recv() {
            if ev.kind == "voice.barge_in" && ev.data["phase"] == "detected" {
                detected_latency = ev.data["latencyMs"].as_f64();
                detected_at_frame = Some(idx);
            }
        }
        if detected_at_frame.is_some() {
            break;
        }
    }
    if detected_at_frame.is_none() {
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline && detected_at_frame.is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
            while let Ok(ev) = rx.try_recv() {
                if ev.kind == "voice.barge_in" && ev.data["phase"] == "detected" {
                    detected_latency = ev.data["latencyMs"].as_f64();
                    detected_at_frame = Some(user_signal.len().saturating_sub(1));
                }
            }
        }
    }
    let latency_ms = detected_latency.expect("Natuerliche kurze Unterbrechung mit 120-ms-Luecke wurde nicht erkannt");
    let wall_ms = user_start.elapsed().as_secs_f64() * 1000.0;
    assert!(latency_ms >= 180.0, "Barge-in-Latenz unerwartet klein: {latency_ms}");
    assert!(latency_ms <= 350.0, "Barge-in-Latenz ueber 350 ms: {latency_ms}");
    assert!(wall_ms <= 500.0, "Barge-in bis Event dauerte zu lange: {wall_ms}");
    assert_eq!(detected_at_frame, Some(9), "Trigger muss nach 6 Kandidatenframes (180 ms) erfolgen");

    // Continue the word briefly, then send 22 silence frames: 660 ms cover
    // the 600-ms barge endpoint plus one AEC tail frame. The old 1550-ms
    // adaptive endpoint would not finalize here.
    let tail_start_idx = user_signal.len();
    for idx in tail_start_idx..(tail_start_idx + 4) {
        let user = continuous_tone_frame(idx, 0.35);
        handle.audio_tx().send(user).await.unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    for frame in silence_frames(22) {
        handle.audio_tx().send(frame).await.unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let after = wait_status(&handle, Duration::from_millis(1500), |s| {
        s.turn_count >= 2
            && s.recent_metrics
                .last()
                .map(|m| m.outcome == "stopped")
                .unwrap_or(false)
    })
    .await;
    assert!(after.echo.accepted_barge_ins >= 1);
    let metrics = after.recent_metrics.last().expect("keine Turn-Metriken");
    assert_eq!(metrics.outcome, "stopped", "Folgeturn muss den Stopp-Befehl erkennen");

    // The STT buffer must contain the full interrupting phrase incl. both
    // speech parts and the 120-ms gap, plus the 600-ms endpoint, and stay well
    // below the old multi-second capture length.
    let buffers = stt_buffers.lock().unwrap();
    assert!(buffers.len() >= 2, "Barge-in hat STT nicht erreicht");
    let speech = &buffers[1];
    let duration_ms = speech.len() as f64 * 1000.0 / 16_000.0;
    assert!(
        duration_ms >= 800.0 && duration_ms <= 1650.0,
        "Barge-in-Pufferlaenge unerwartet: {duration_ms:.1} ms (600-ms-Endpunkt + Phrase erwartet)"
    );
    let frames: Vec<&[f32]> = speech.chunks(480).collect();
    // Threshold 0.02 (-34 dBFS): AEC3-clean near-end frames can be attenuated
    // to around -30 dBFS during double talk but are still valid speech (the
    // warm-up echo residual is ~-80 dBFS).
    let active_in_phrase = frames
        .iter()
        .take(14)
        .filter(|frame| frame_rms(**frame) > 0.02)
        .count();
    assert!(
        active_in_phrase >= 5,
        "Barge-in-Puffer enthaelt nicht die vollstaendige kurze Phrase (nur {active_in_phrase} aktive Frames in den ersten 420 ms)"
    );
    handle.shutdown().await;
}

/// A follow-up onset that starts during the 400-ms post-speech echo guard
/// must be preserved. The speech begins with a quiet 150-ms syllable inside
/// the guard and continues loudly after it; the promoted guard pre-roll keeps
/// the quiet onset in the STT buffer.
#[tokio::test]
async fn hf04_followup_onset_inside_post_speech_guard_is_preserved() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = base_config();
    cfg.config_dir = Some(dir.path().to_path_buf());
    cfg.voice.post_speech_guard_ms = 400;
    cfg.voice.echo_mode = "off".to_string();
    cfg.vad.adaptive_endpoint = false;
    cfg.vad.speech_end_ms = 450;
    cfg.vad.pause_ms = 250;
    let input = Arc::new(ManualInput::microphone("Testmikrofon"));
    let input_trait: Arc<dyn InputControl> = input.clone();
    let sink: Arc<dyn AudioSink> = Arc::new(FileSink::new(false));
    let stt_buffers = Arc::new(Mutex::new(Vec::<Vec<f32>>::new()));
    let handle = spawn_engine(
        cfg,
        EngineDeps {
            stt: Arc::new(RecordingStt::new(stt_buffers.clone(), &["Status bitte", "Status bitte"])),
            tts: Arc::new(MockTts::new(24.0)),
            brain: Arc::new(LongBrain),
            sink,
            input: input_trait,
            wake: None,
            voice_id: None,
        },
    );
    wait_status(&handle, Duration::from_secs(1), |s| s.capturing).await;

    // First normal hands-free turn (fast non-realtime sink).
    for frame in vec![tone_frame(0.35); 12] {
        handle.audio_tx().send(frame).await.unwrap();
    }
    for frame in silence_frames(20) {
        handle.audio_tx().send(frame).await.unwrap();
    }
    wait_status(&handle, Duration::from_secs(5), |s| {
        s.turn_count == 1
            && s.last_metrics.as_ref().map(|m| m.outcome == "completed").unwrap_or(false)
            && s.state == VoiceState::FollowUp
    })
    .await;

    // Guard is now active for ~400 ms. 90 ms silence, then a quiet 150-ms
    // onset (amp 0.05), then loud continuation (amp 0.35).
    for _ in 0..3 {
        handle.audio_tx().send(vec![0.0_f32; 480]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    for _ in 0..5 {
        handle.audio_tx().send(tone_frame(0.05)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    for _ in 0..16 {
        handle.audio_tx().send(tone_frame(0.35)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    for frame in silence_frames(20) {
        handle.audio_tx().send(frame).await.unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    wait_status(&handle, Duration::from_secs(3), |s| s.turn_count >= 2).await;
    let deadline = Instant::now() + Duration::from_secs(3);
    while stt_buffers.lock().unwrap().len() < 2 {
        assert!(Instant::now() < deadline, "Folgeturn hat STT nicht erreicht");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let buffers = stt_buffers.lock().unwrap();
    assert!(buffers.len() >= 2, "Folgeturn hat STT nicht erreicht");
    let followup = &buffers[1];
    let frames: Vec<&[f32]> = followup.chunks(480).collect();
    let quiet_onset_frames = frames
        .iter()
        .take(24)
        .filter(|frame| {
            let rms = frame_rms(**frame);
            rms > 0.012 && rms < 0.07
        })
        .count();
    assert!(
        quiet_onset_frames >= 4,
        "Onset waehrend des Post-Speech-Guards ging verloren (nur {quiet_onset_frames} leise Onset-Frames im Puffer)"
    );
    handle.shutdown().await;
}
