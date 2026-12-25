use std::path::Path;
use ferrum_voice::wake_worker::{WakeWorker, WakeWorkerOptions};
use ferrum_voice::audio_io::{AudioSink, InputControl, ManualInput, NullSink};
use ferrum_voice::config::EngineConfig;
use ferrum_voice::engine::{spawn_engine, EngineDeps, VoiceMode};
use ferrum_voice::providers::brain_http::SseDecoder;
use ferrum_voice::providers::mock::{MockBrain, MockStt, MockTts};
use ferrum_voice::server::start_http_server;
use futures_util::StreamExt;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

/// Stand-in for the wake sidecar: announces `ready` and drains stdin. The
/// default engine "hybrid" expects a live worker, otherwise health is degraded.
const FAKE_WAKE: &str = r#"import sys
print('{"type": "ready"}', flush=True)
while sys.stdin.buffer.read(4096):
    pass
"#;

async fn fake_wake() -> (tempfile::TempDir, Arc<WakeWorker>) {
    let dir = tempfile::tempdir().unwrap();
    for name in ["melspectrogram.onnx", "embedding_model.onnx", "hey_jarvis_v0.1.onnx"] {
        std::fs::write(dir.path().join(name), b"fake").unwrap();
    }
    let script = dir.path().join("fake_wake.py");
    std::fs::write(&script, FAKE_WAKE).unwrap();
    // On Windows "python" may only be the store alias; the voice venv is the product's interpreter.
    let python = std::env::var("FERRUM_TEST_PYTHON").unwrap_or_else(|_| {
        let venv = std::env::var_os("USERPROFILE")
            .map(|home| Path::new(&home).join(".ferrum/voice-venv-v05/Scripts/python.exe"))
            .filter(|path| path.is_file());
        venv.map(|path| path.display().to_string()).unwrap_or_else(|| "python".to_string())
    });
    let worker = WakeWorker::spawn(WakeWorkerOptions {
        python,
        script,
        models_dir: dir.path().to_path_buf(),
        threshold: 0.5,
        warmup_frames: 0,
    })
    .await
    .expect("fake wake sidecar");
    (dir, worker)
}

fn test_engine(wake: Option<Arc<WakeWorker>>) -> (ferrum_voice::engine::EngineHandle, Arc<ManualInput>) {
    let mut cfg = EngineConfig::default();
    cfg.brain.provider = "mock".to_string();
    cfg.stt.provider = "mock".to_string();
    cfg.tts.provider = "mock".to_string();
    let input = Arc::new(ManualInput::wav_file("http-test"));
    let input_trait: Arc<dyn InputControl> = input.clone();
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(false));
    let handle = spawn_engine(
        cfg,
        EngineDeps {
            stt: Arc::new(MockStt::new("Status bitte")),
            tts: Arc::new(MockTts::new(24.0)),
            brain: Arc::new(MockBrain::new(1)),
            sink,
            input: input_trait,
            wake,
            voice_id: None,
        },
    );
    (handle, input)
}

#[tokio::test]
async fn http_auth_cors_status_modes_and_sse_events() {
    const TOKEN: &str = "test-token-0123456789";
    const ORIGIN: &str = "http://127.0.0.1:3000";
    let (_wake_dir, wake) = fake_wake().await;
    let (engine, _input) = test_engine(Some(wake));
    let server = start_http_server("127.0.0.1:0", engine.clone(), TOKEN.to_string(), vec![ORIGIN.to_string()])
        .await
        .expect("server start");
    let base = format!("http://{}", server.addr);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // Health requires bearer auth.
    let unauth = client.get(format!("{base}/health")).send().await.unwrap();
    assert_eq!(unauth.status().as_u16(), 401);
    let body: Value = unauth.json().await.unwrap();
    assert_eq!(body["error"]["code"], "unauthorized");

    let health: Value = client
        .get(format!("{base}/health"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["ok"], true);
    assert_eq!(health["service"], "ferrum-voice");
    assert_eq!(health["proto"], "ferrum.voice.v1");
    assert_eq!(health["mock"], true);
    assert_eq!(health["providers"]["stt"]["mock"], true);
    assert!(health["providers"]["tts"]["provider"].as_str().unwrap().contains("mock"));

    let status: Value = client
        .get(format!("{base}/v1/voice/status"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["proto"], "ferrum.voice.v1");
    assert_eq!(status["state"], "idle");
    // Residency status contract: both flags are always present as booleans.
    assert_eq!(status["tts_busy"], Value::Bool(false));
    assert_eq!(status["playback_active"], Value::Bool(false));
    assert_eq!(status["mode"], "normal");
    assert_eq!(status["input"]["source"], "wav-file");
    assert_eq!(status["input"]["live"], false);

    // Device listing reports honest availability on Linux vs Windows.
    let devices: Value = client
        .get(format!("{base}/v1/voice/devices"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(devices.get("available").is_some());
    assert!(devices.get("activeInput").is_some());
    assert!(devices.get("activeOutput").is_some());

    // CORS preflight: allowed origin gets 204 + allow-origin, foreign origin is rejected.
    let preflight = client
        .request(reqwest::Method::OPTIONS, format!("{base}/v1/voice/status"))
        .header("Origin", ORIGIN)
        .header("Access-Control-Request-Method", "GET")
        .header("Access-Control-Request-Headers", "authorization")
        .send()
        .await
        .unwrap();
    assert_eq!(preflight.status().as_u16(), 204);
    assert_eq!(preflight.headers().get("access-control-allow-origin").unwrap(), ORIGIN);
    let bad_preflight = client
        .request(reqwest::Method::OPTIONS, format!("{base}/v1/voice/status"))
        .header("Origin", "http://evil.example")
        .header("Access-Control-Request-Method", "GET")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_preflight.status().as_u16(), 403);

    // Invalid mode -> 400 error envelope.
    let bad = client
        .post(format!("{base}/v1/voice/mode"))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({"mode": "turbo"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status().as_u16(), 400);
    let bad_body: Value = bad.json().await.unwrap();
    assert_eq!(bad_body["error"]["code"], "invalid_mode");

    // SSE stream: snapshot first, then real state events from commands.
    let sse_response = client
        .get(format!("{base}/v1/voice/events"))
        .bearer_auth(TOKEN)
        .header("Accept", "text/event-stream")
        .send()
        .await
        .unwrap();
    assert_eq!(sse_response.status().as_u16(), 200);
    let mut stream = sse_response.bytes_stream();
    let mut decoder = SseDecoder::default();
    let mut events: Vec<Value> = Vec::new();

    let first_chunk = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("snapshot timeout")
        .expect("stream ended")
        .expect("chunk read error");
    for ev in decoder.push(&first_chunk) {
        events.push(serde_json::from_str(&ev.data).expect("SSE data must be JSON"));
    }
    assert!(events.iter().any(|e| e["type"] == "voice.snapshot"), "snapshot event missing: {events:?}");
    let snapshot = events.iter().find(|e| e["type"] == "voice.snapshot").unwrap();
    assert_eq!(snapshot["proto"], "ferrum.voice.v1");
    assert_eq!(snapshot["data"]["state"], "idle");

    // Trigger real state changes via HTTP.
    let mode_resp = client
        .post(format!("{base}/v1/voice/mode"))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({"mode": "gaming"}))
        .send()
        .await
        .unwrap();
    assert_eq!(mode_resp.status().as_u16(), 200);
    let mode_json: Value = mode_resp.json().await.unwrap();
    assert_eq!(mode_json["ok"], true);
    assert_eq!(mode_json["status"]["state"], "gaming");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut saw_gaming_state = false;
    while tokio::time::Instant::now() < deadline && !saw_gaming_state {
        let next = tokio::time::timeout(Duration::from_millis(500), stream.next()).await;
        let Ok(Some(Ok(chunk))) = next else { break };
        for ev in decoder.push(&chunk) {
            if let Ok(value) = serde_json::from_str::<Value>(&ev.data) {
                if value["type"] == "voice.state" && value["data"]["state"] == "gaming" {
                    saw_gaming_state = true;
                }
                events.push(value);
            }
        }
    }
    assert!(saw_gaming_state, "voice.state gaming fehlt im SSE-Stream: {events:?}");

    // Listen + wake + interrupt endpoints accept commands and return status.
    let listen: Value = client
        .post(format!("{base}/v1/voice/listen"))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({"enabled": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listen["ok"], true);
    assert_eq!(listen["status"]["hands_free"], true);

    let wake: Value = client
        .post(format!("{base}/v1/voice/wake"))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({"enabled": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(wake["ok"], true);
    assert_eq!(wake["status"]["wake_word"], true);

    let interrupt: Value = client
        .post(format!("{base}/v1/voice/interrupt"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(interrupt["ok"], true);

    // V03: mute endpoint, settings and voice-ID status.
    let muted: Value = client
        .post(format!("{base}/v1/voice/mute"))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({"muted": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(muted["ok"], true);
    assert_eq!(muted["status"]["state"], "muted");
    assert_eq!(muted["status"]["muted"], true);
    let unmuted: Value = client
        .post(format!("{base}/v1/voice/mute"))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({"muted": false}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    // Mode is still gaming from the earlier step; leaving Muted returns to the base state of that mode.
    assert_eq!(unmuted["status"]["state"], "gaming");
    assert_eq!(unmuted["status"]["muted"], false);

    let settings: Value = client
        .get(format!("{base}/v1/voice/settings"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(settings["ok"], true);
    assert_eq!(settings["settings"]["wake_engine"], "hybrid");
    assert_eq!(settings["voiceId"]["enrolled"], false);

    let bad_settings = client
        .post(format!("{base}/v1/voice/settings"))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({"volume": 9.0}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_settings.status().as_u16(), 400);
    let bad_body: Value = bad_settings.json().await.unwrap();
    assert_eq!(bad_body["error"]["code"], "invalid_config");

    let updated: Value = client
        .post(format!("{base}/v1/voice/settings"))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({"volume": 0.8, "tts_speed": 1.1, "followup_ms": 8000}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(updated["ok"], true);
    assert!((updated["settings"]["volume"].as_f64().unwrap() - 0.8).abs() < 1e-3);
    assert_eq!(updated["settings"]["followup_ms"], 8000);
    assert_eq!(updated["restartRequired"], false);

    let voiceid: Value = client
        .get(format!("{base}/v1/voice/voiceid"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(voiceid["ok"], true);
    assert_eq!(voiceid["voiceId"]["available"], false);
    let enroll = client
        .post(format!("{base}/v1/voice/voiceid/enroll"))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(enroll.status().as_u16(), 409);

    let unknown = client
        .get(format!("{base}/v1/voice/nope"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status().as_u16(), 404);

    server.shutdown().await;
    engine.shutdown().await;
}

#[tokio::test]
async fn tts_residency_unload_needs_auth_and_reports_honestly() {
    const TOKEN: &str = "test-token-0123456789";
    let (_wake_dir, wake) = fake_wake().await;
    let (engine, _input) = test_engine(Some(wake));
    let server = start_http_server("127.0.0.1:0", engine.clone(), TOKEN.to_string(), vec![])
        .await
        .expect("server start");
    let url = format!("http://{}/v1/voice/residency/unload", server.addr);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    assert_eq!(client.post(&url).send().await.unwrap().status().as_u16(), 401);
    let response = client.post(&url).bearer_auth(TOKEN).send().await.unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.unwrap();
    // The mock holds no GPU model, so nothing may be reported as unloaded.
    assert_eq!((body["ok"].as_bool(), body["unloaded"].as_bool()), (Some(true), Some(false)));
    server.shutdown().await;
}

#[tokio::test]
async fn server_requires_long_enough_token_and_loopback_bind() {
    let (engine, _input) = test_engine(None);
    let err = start_http_server("127.0.0.1:0", engine.clone(), "short".to_string(), vec![])
        .await
        .err()
        .expect("short token must be rejected");
    assert_eq!(err.code, "invalid_config");
    let err = start_http_server("0.0.0.0:0", engine.clone(), "test-token-0123456789".to_string(), vec![])
        .await
        .err()
        .expect("non-loopback bind must be rejected");
    assert_eq!(err.code, "invalid_config");
    let _ = VoiceMode::Normal;
    engine.shutdown().await;
}
