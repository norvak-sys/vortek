//! V05B-HF04 integration tests: pronunciation preview, persistent voice
//! controls, custom dictionary and the explicit-only correction API.

use ferrum_voice::audio_io::{AudioSink, InputControl, ManualInput, NullSink};
use ferrum_voice::config::EngineConfig;
use ferrum_voice::engine::{spawn_engine, EngineDeps, EngineHandle};
use ferrum_voice::providers::mock::{MockBrain, MockStt, MockTts};
use ferrum_voice::server::start_http_server;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const TOKEN: &str = "hf04-test-token-0123456789";

fn unique_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("ferrum-hf04-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn test_engine(config_dir: Option<PathBuf>) -> EngineHandle {
    let mut cfg = EngineConfig::default();
    cfg.brain.provider = "mock".to_string();
    cfg.stt.provider = "mock".to_string();
    cfg.tts.provider = "mock".to_string();
    cfg.config_dir = config_dir;
    let input = Arc::new(ManualInput::wav_file("hf04-test"));
    let input_trait: Arc<dyn InputControl> = input;
    let sink: Arc<dyn AudioSink> = Arc::new(NullSink::new(false));
    spawn_engine(
        cfg,
        EngineDeps {
            stt: Arc::new(MockStt::new("Test")),
            tts: Arc::new(MockTts::new(24.0)),
            brain: Arc::new(MockBrain::new(1)),
            sink,
            input: input_trait,
            wake: None,
            voice_id: None,
        },
    )
}

async fn start(engine: EngineHandle) -> (String, ferrum_voice::server::HttpServer, reqwest::Client) {
    let server = start_http_server("127.0.0.1:0", engine, TOKEN.to_string(), vec![])
        .await
        .expect("server start");
    let base = format!("http://{}", server.addr);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    (base, server, client)
}

#[tokio::test]
async fn voice_controls_persist_and_reset_to_defaults() {
    let dir = unique_temp_dir("persist");
    let engine = test_engine(Some(dir.clone()));
    let (base, _server, client) = start(engine).await;

    // Defaults are natural: Kokoro Victoria, speed 1.0, 130 ms pause.
    let status: Value = client
        .get(format!("{base}/v1/voice/status"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["settings"]["voice_profile"], "kokoro_victoria");
    assert_eq!(status["settings"]["sentence_pause_ms"], 130);
    assert!(status["settings"]["voice_speeds"].as_object().unwrap().is_empty());
    assert!(status["settings"]["pronunciation_entries"].as_array().unwrap().is_empty());

    // Save per-voice speed, sentence pause and a custom dictionary entry.
    let saved: Value = client
        .post(format!("{base}/v1/voice/settings"))
        .bearer_auth(TOKEN)
        .json(&json!({
            "voice_profile": "kokoro_victoria",
            "voice_speeds": {"kokoro_victoria": 1.2},
            "sentence_pause_ms": 180,
            "pronunciation_entries": [{
                "term": "Jarvis",
                "ipa_kokoro": "dʒˈɑːvɪs",
                "text_pocket": "Dschawis",
                "enabled": true
            }]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(saved["ok"], true);
    let saved_speed = saved["settings"]["voice_speeds"]["kokoro_victoria"].as_f64().unwrap();
    assert!((saved_speed - 1.2).abs() < 1e-3, "speed persisted: {saved_speed}");
    assert_eq!(saved["settings"]["sentence_pause_ms"], 180);
    assert_eq!(saved["settings"]["pronunciation_entries"][0]["term"], "Jarvis");

    // Persisted on disk for the next start (no recompilation).
    let path = dir.join("voice-settings.json");
    let raw = std::fs::read_to_string(&path).expect("voice-settings.json written");
    assert!(raw.contains("Jarvis"), "custom entry persisted: {raw}");
    assert!(raw.contains("kokoro_victoria"));
    assert!(raw.contains("180"));

    // Invalid values are rejected without changing the stored settings.
    let bad_speed = client
        .post(format!("{base}/v1/voice/settings"))
        .bearer_auth(TOKEN)
        .json(&json!({"voice_speeds": {"kokoro_victoria": 9.0}}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_speed.status().as_u16(), 400);
    let bad_entry = client
        .post(format!("{base}/v1/voice/settings"))
        .bearer_auth(TOKEN)
        .json(&json!({"pronunciation_entries": [{"term": "X", "ipa_kokoro": "ABC(de)"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_entry.status().as_u16(), 400);

    // Preview applies custom variants per engine and reports the per-voice speed.
    let kokoro: Value = client
        .post(format!("{base}/v1/voice/pronunciation/preview"))
        .bearer_auth(TOKEN)
        .json(&json!({"text": "Jarvis prueft die Updates.", "voice_profile": "kokoro_victoria"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(kokoro["engine"], "kokoro");
    let preview_speed = kokoro["speed"].as_f64().unwrap();
    assert!((preview_speed - 1.2).abs() < 1e-3, "preview speed: {preview_speed}");
    assert_eq!(kokoro["speedSupported"], true);
    assert!(kokoro["plan"]["engine_text"].as_str().unwrap().contains("[dʒˈɑːvɪs]"));
    assert!(kokoro["plan"]["ipa"].as_str().unwrap().contains("Jarvis"));
    let pocket: Value = client
        .post(format!("{base}/v1/voice/pronunciation/preview"))
        .bearer_auth(TOKEN)
        .json(&json!({"text": "Jarvis prueft die Updates.", "voice_profile": "pocket_juergen"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pocket["engine"], "pocket");
    assert_eq!(pocket["speedSupported"], false);
    assert!(pocket["plan"]["engine_text"].as_str().unwrap().contains("Dschawis"));
    assert!(!pocket["plan"]["engine_text"].as_str().unwrap().contains('['));

    // Reset restores the defaults and clears speeds/dictionary.
    let reset: Value = client
        .post(format!("{base}/v1/voice/settings/reset"))
        .bearer_auth(TOKEN)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reset["ok"], true);
    assert_eq!(reset["reset"], true);
    assert_eq!(reset["settings"]["voice_profile"], "kokoro_victoria");
    assert_eq!(reset["settings"]["sentence_pause_ms"], 130);
    assert!(reset["settings"]["voice_speeds"].as_object().unwrap().is_empty());
    assert!(reset["settings"]["pronunciation_entries"].as_array().unwrap().is_empty());
    let raw_after = std::fs::read_to_string(&path).expect("voice-settings.json after reset");
    assert!(!raw_after.contains("Jarvis"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn dictionary_preview_and_correction_api_are_explicit_only() {
    let engine = test_engine(None);
    let (base, _server, client) = start(engine).await;

    // Built-in dictionary and marker policy are exposed for the live UI.
    let dict: Value = client
        .get(format!("{base}/v1/voice/pronunciation"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(dict["defaultVoiceProfile"], "kokoro_victoria");
    assert!(dict["builtinCount"].as_u64().unwrap() >= 30);
    let engines = dict["engines"].as_array().unwrap();
    for expected in ["kokoro", "pocket", "piper", "general"] {
        assert!(engines.iter().any(|e| e == expected), "engine {expected} missing");
    }
    assert!(dict["markersPolicy"].as_str().unwrap().contains("entfernt"));

    // Kokoro preview: direct IPA, marker removal, no raw markers in engine text.
    let k: Value = client
        .post(format!("{base}/v1/voice/pronunciation/preview"))
        .bearer_auth(TOKEN)
        .json(&json!({
            "text": "Die (en)Updates(de) für Computer, Software und Hardware laufen stabil. Ferrum Labs prüft GPU-Temperatur und Gateways.",
            "voice_profile": "kokoro_victoria"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(k["ok"], true);
    assert_eq!(k["engine"], "kokoro");
    assert_eq!(k["plan"]["context_language"], "de");
    assert_eq!(k["plan"]["markers_removed"], 2);
    let ktext = k["plan"]["engine_text"].as_str().unwrap();
    assert!(ktext.contains("[ˈʌpdeɪts]"), "Kokoro IPA for Updates: {ktext}");
    assert!(!ktext.contains("(en)") && !ktext.contains("(de)"));
    assert!(!k["plan"]["fallback_text"].as_str().unwrap().contains('['));
    assert!(k["plan"]["segments"].as_array().unwrap().iter().any(|s| s["type"] == "ipa"));
    assert!(k["plan"]["original"].as_str().unwrap().contains("(en)Updates(de)"));

    // Pocket preview uses its own text spellings, never Kokoro IPA.
    let p: Value = client
        .post(format!("{base}/v1/voice/pronunciation/preview"))
        .bearer_auth(TOKEN)
        .json(&json!({
            "text": "Die Updates für Computer und Gigabytes laufen stabil.",
            "voice_profile": "pocket_juergen"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(p["engine"], "pocket");
    let ptext = p["plan"]["engine_text"].as_str().unwrap();
    assert!(ptext.contains("Apdeits"), "Pocket spelling: {ptext}");
    assert!(ptext.contains("Komputer"));
    assert!(!ptext.contains('ˈ') && !ptext.contains('['));
    assert!(p["plan"]["ipa"].is_null());
    assert_eq!(p["speedSupported"], false);
    assert!(!p["speedNote"].as_str().unwrap().is_empty());

    // Empty preview text and unknown voice profiles are rejected.
    let empty = client
        .post(format!("{base}/v1/voice/pronunciation/preview"))
        .bearer_auth(TOKEN)
        .json(&json!({"text": "   "}))
        .send()
        .await
        .unwrap();
    assert_eq!(empty.status().as_u16(), 400);
    let bad_profile = client
        .post(format!("{base}/v1/voice/pronunciation/preview"))
        .bearer_auth(TOKEN)
        .json(&json!({"text": "Die Updates laufen.", "voice_profile": "gibt_es_nicht"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_profile.status().as_u16(), 400);
    let bad_profile_body: Value = bad_profile.json().await.unwrap();
    assert_eq!(bad_profile_body["error"]["code"], "invalid_profile");

    // Spoken correction: candidate only, no automatic dictionary mutation.
    let cand: Value = client
        .post(format!("{base}/v1/voice/pronunciation/correction/candidate"))
        .bearer_auth(TOKEN)
        .json(&json!({
            "utterance": "Jarvis, sprich dieses Wort anders aus.",
            "term": "Jarvis",
            "ipa_kokoro": "dʒˈɑːvɪs",
            "text_pocket": "Dschawis"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cand["ok"], true);
    assert_eq!(cand["applied"], false);
    assert_eq!(cand["requiresConfirmation"], true);
    assert_eq!(cand["candidate"]["detected"], true);
    assert_eq!(cand["candidate"]["applied"], false);
    assert_eq!(cand["candidate"]["term"], "Jarvis");

    let before: Value = client
        .get(format!("{base}/v1/voice/status"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(before["settings"]["pronunciation_entries"].as_array().unwrap().is_empty());

    // Apply without explicit confirmation is rejected.
    let unconfirmed = client
        .post(format!("{base}/v1/voice/pronunciation/correction/apply"))
        .bearer_auth(TOKEN)
        .json(&json!({
            "confirm": false,
            "entry": {"term": "Jarvis", "ipa_kokoro": "dʒˈɑːvɪs", "text_pocket": "Dschawis", "enabled": true}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(unconfirmed.status().as_u16(), 400);
    let unconfirmed_body: Value = unconfirmed.json().await.unwrap();
    assert_eq!(unconfirmed_body["error"]["code"], "confirmation_required");

    // Explicit apply adds the validated entry.
    let applied: Value = client
        .post(format!("{base}/v1/voice/pronunciation/correction/apply"))
        .bearer_auth(TOKEN)
        .json(&json!({
            "confirm": true,
            "entry": {"term": "Jarvis", "ipa_kokoro": "dʒˈɑːvɪs", "text_pocket": "Dschawis", "enabled": true}
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(applied["ok"], true);
    assert_eq!(applied["applied"], true);
    assert_eq!(applied["explicit"], true);
    assert_eq!(applied["count"], 1);

    // The new entry is used in previews immediately, and reset removes it.
    let k2: Value = client
        .post(format!("{base}/v1/voice/pronunciation/preview"))
        .bearer_auth(TOKEN)
        .json(&json!({"text": "Jarvis ist da.", "voice_profile": "kokoro_victoria"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(k2["plan"]["engine_text"].as_str().unwrap().contains("[dʒˈɑːvɪs]"));
    let reset: Value = client
        .post(format!("{base}/v1/voice/settings/reset"))
        .bearer_auth(TOKEN)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(reset["settings"]["pronunciation_entries"].as_array().unwrap().is_empty());
}
