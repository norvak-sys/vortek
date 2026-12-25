use serde_json::Value;
use std::process::Command;

#[test]
fn cli_once_mock_produces_json_and_wav() {
    let dir = tempfile::tempdir().unwrap();
    let out_wav = dir.path().join("cli-mock.wav");
    let exe = env!("CARGO_BIN_EXE_ferrum-voice");
    let output = Command::new(exe)
        // The child is not a test binary itself: give it the isolated profile.
        .env("FERRUM_TEST_PROFILE_ROOT", dir.path())
        .args([
            "--once",
            "--mock",
            "--once-ms",
            "650",
            "--output-wav",
        ])
        .arg(&out_wav)
        .output()
        .expect("ferrum-voice start");
    assert!(
        output.status.success(),
        "exit={:?}\nstdout={}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).expect("stdout must be JSON");
    assert_eq!(value["ok"], true);
    assert_eq!(value["state"], "idle");
    assert_eq!(value["proto"], "ferrum.voice.v1");
    assert_eq!(value["providers"]["input"]["source"], "synthetic");
    assert_eq!(value["providers"]["input"]["live"], false);
    assert_eq!(value["providers"]["output"]["backend"], "wav-file");
    assert_eq!(value["providers"]["output"]["live"], false);
    assert_eq!(value["providers"]["stt"]["mock"], true);
    assert_eq!(value["providers"]["tts"]["mock"], true);
    assert_eq!(value["providers"]["brain"]["mock"], true);
    let metrics = &value["metrics"];
    assert_eq!(metrics["outcome"], "completed");
    assert_eq!(metrics["stt_mock"], true);
    assert_eq!(metrics["tts_mock"], true);
    assert_eq!(metrics["brain_mock"], true);
    assert!(metrics["ttfa_ms"].as_f64().unwrap() >= 0.0);
    assert!(value["outputWav"].as_str().unwrap().ends_with("cli-mock.wav"));
    let bytes = std::fs::read(&out_wav).expect("output wav exists");
    assert!(bytes.len() > 44 + 1000, "WAV enthaelt Audiodaten");
    assert_eq!(&bytes[..4], b"RIFF");
}
