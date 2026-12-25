use ferrum_voice::audio::{read_wav_mono_f32, write_wav_i16};
use ferrum_voice::audio_io::{
    AudioSink, FileSink, InputControl, NullSink, PlaybackOutcome, ToneInput, WavInput,
};
use std::f32::consts::PI;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn sine(freq: f32, amp: f32, sr: u32, secs: f32) -> Vec<f32> {
    let n = (sr as f32 * secs) as usize;
    (0..n)
        .map(|i| (2.0 * PI * freq * i as f32 / sr as f32).sin() * amp)
        .collect()
}

#[tokio::test]
async fn wav_input_replays_frames_and_sets_finished() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.wav");
    let original = sine(300.0, 0.3, 16_000, 1.0);
    write_wav_i16(&path, &original, 16_000).unwrap();
    let input = Arc::new(WavInput::load(&path, 30, 0).unwrap());
    assert_eq!(input.info().source, "wav-file");
    assert!(!input.info().live);
    assert!((input.duration_ms() - 1000.0).abs() < 5.0);
    let (tx, mut rx) = mpsc::channel(256);
    let finished = input.finished_flag();
    InputControl::start(input.as_ref(), tx).unwrap();
    let mut frames = Vec::new();
    while let Some(frame) = rx.recv().await {
        frames.push(frame);
    }
    assert!(finished.load(Ordering::SeqCst));
    assert_eq!(frames.len(), 34, "1000 ms in 30-ms-Frames (letzter Frame 10 ms)");
    assert_eq!(frames[0].len(), 480);
    assert_eq!(frames.iter().map(|f| f.len()).sum::<usize>(), 16_000);
    InputControl::stop(input.as_ref());
}

#[tokio::test]
async fn file_sink_saves_valid_wav_and_reports_not_live() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out.wav");
    let sink = FileSink::new(false);
    assert!(!sink.info().live);
    assert!(!sink.realtime());
    let samples = sine(440.0, 0.4, 22_050, 0.5);
    let cancel = CancellationToken::new();
    let outcome = sink.play_chunk(samples.clone(), 22_050, &cancel).await.unwrap();
    assert_eq!(outcome, PlaybackOutcome::Played);
    assert!((sink.duration_ms() - 500.0).abs() < 5.0);
    sink.save_wav(&path).unwrap();
    let (back, sr) = read_wav_mono_f32(&path).unwrap();
    assert_eq!(sr, 22_050);
    assert_eq!(back.len(), samples.len());
    assert!((back[100] - samples[100]).abs() < 1e-3);
}

#[tokio::test]
async fn file_sink_resamples_second_chunk_to_first_rate() {
    let sink = FileSink::new(false);
    let cancel = CancellationToken::new();
    sink.play_chunk(sine(220.0, 0.2, 16_000, 0.25), 16_000, &cancel).await.unwrap();
    sink.play_chunk(sine(220.0, 0.2, 22_050, 0.25), 22_050, &cancel).await.unwrap();
    let samples = sink.samples();
    assert_eq!(samples.len(), 8_000, "beide Chunks muessen auf 16 kHz resampelt werden");
    assert!((sink.duration_ms() - 500.0).abs() < 5.0);
}

#[tokio::test]
async fn realtime_null_sink_is_cancelled_promptly() {
    let sink = Arc::new(NullSink::new(true));
    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    let sink_clone = sink.clone();
    let handle = tokio::spawn(async move {
        sink_clone
            .play_chunk(vec![0.1; 16_000 * 5], 16_000, &cancel_clone)
            .await
            .unwrap()
    });
    tokio::time::sleep(Duration::from_millis(60)).await;
    let started = std::time::Instant::now();
    cancel.cancel();
    let outcome = handle.await.unwrap();
    assert_eq!(outcome, PlaybackOutcome::Cancelled);
    assert!(started.elapsed() < Duration::from_millis(200));
    assert!(sink.played_ms() < 400.0);
}

#[tokio::test]
async fn tone_input_is_marked_synthetic_and_paced() {
    let input = ToneInput::new();
    let info = input.info();
    assert_eq!(info.source, "synthetic");
    assert!(!info.live);
    assert_eq!(info.backend, "synthetic-tone");
    let (tx, mut rx) = mpsc::channel(64);
    InputControl::start(&input, tx).unwrap();
    let started = std::time::Instant::now();
    let mut frames = Vec::new();
    for _ in 0..3 {
        frames.push(tokio::time::timeout(Duration::from_millis(400), rx.recv()).await.unwrap().unwrap());
    }
    assert!(started.elapsed() >= Duration::from_millis(50), "Testsignal muss getaktet sein");
    assert!(frames.iter().all(|f| f.len() == 480));
    assert!(frames.iter().flatten().any(|s| s.abs() > 0.1));
    InputControl::stop(&input);
    tokio::time::sleep(Duration::from_millis(80)).await;
    while rx.try_recv().is_ok() {}
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(rx.try_recv().is_err(), "stop muss das Testsignal beenden");
}
