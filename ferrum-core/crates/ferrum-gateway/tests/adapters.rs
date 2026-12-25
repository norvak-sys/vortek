//! Tests for the E01-A contract endpoints and the JARVIS stdio adapter.
//! A scripted mock child speaks `e01b-stdio/1`; no real JARVIS process is needed.

use std::{
    io,
    path::PathBuf,
    sync::{
        mpsc::{self, Sender},
        Arc, Mutex,
    },
    time::Duration,
};

use axum::{
    body::Body,
    http::{header, Method, Request, StatusCode},
    Router,
};
use ferrum_gateway::{
    build_router, build_router_with_jarvis,
    config::{Config, ProviderSpec},
    contract,
    jarvis::{IdentityMode, JarvisBridge, JarvisChild, JarvisConfig},
    providers::mock::MockBehavior,
};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

type Script = Arc<dyn Fn(Value) -> Vec<Value> + Send + Sync>;

struct MockChild {
    tx: Sender<String>,
    script: Script,
}

impl JarvisChild for MockChild {
    fn write_line(&mut self, line: &str) -> io::Result<()> {
        let request: Value = serde_json::from_str(line)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let id = request.get("id").cloned().unwrap_or(json!(0));
        for event in (self.script)(request) {
            let line = json!({
                "id": id,
                "event": event["event"],
                "data": event["data"]
            })
            .to_string();
            let _ = self.tx.send(line);
        }
        Ok(())
    }

    fn kill(&mut self) {}
}

fn base_config(jarvis: JarvisConfig) -> Config {
    let mut config = Config::for_test(
        "test-token",
        vec![ProviderSpec::Mock {
            name: "mock".to_string(),
            model: "ferrum-mock-1".to_string(),
            behavior: MockBehavior::Success,
            delay: Duration::ZERO,
            timeout: None,
        }],
        8192,
        Duration::from_millis(1000),
    );
    config.jarvis = jarvis;
    config
}

fn mock_jarvis_config() -> JarvisConfig {
    JarvisConfig {
        enabled: true,
        binary: Some(PathBuf::from("mock-jarvis")),
        personal: false,
        allow_fcc: false,
        identity_mode: IdentityMode::Legacy,
    }
}

fn status_data(mode: &str) -> Value {
    json!({
        "protocol": "e01b-stdio/1",
        "connected": true,
        "mode": mode,
        "active": null,
        "state": "ready",
        "personalOptIn": false,
        "fccOptIn": false
    })
}

fn default_script(request: &Value) -> Vec<Value> {
    let op = request["op"].as_str().unwrap_or("");
    match op {
        "status" | "hello" => {
            vec![json!({"event": "done", "data": status_data("ECO")})]
        }
        "capabilities" => vec![json!({
            "event": "done",
            "data": {
                "registry": [
                    {"name": "system.status", "access": "read", "available": true},
                    {"name": "hardware.temperature", "access": "read", "available": true},
                    {"name": "hardware.memory", "access": "read", "available": true},
                    {"name": "hardware.load", "access": "read", "available": true},
                    {"name": "cooling.status", "access": "read", "available": true}
                ],
                "stream": true,
                "cancel": true,
                "modes": ["ECO", "LOCAL", "GAMING", "OFFLINE", "ONLINE"],
                "fccOptIn": false
            }
        })],
        "telemetry" => vec![json!({
            "event": "done",
            "data": {
                "source": {
                    "source": "Ferrum Core",
                    "trust": "J04SIG2",
                    "profile": "normal",
                    "checkedMs": 1797176216863u64,
                    "cached": false,
                    "readUs": 120
                },
                "values": {
                    "cpu": {"state": "fresh", "value": 12.5, "unit": "%", "ageMs": 200},
                    "gpu": {"state": "fresh", "value": 46.0, "unit": "%", "ageMs": 300},
                    "cpuTemp": {"state": "missing"},
                    "gpuTemp": {"state": "fresh", "value": 48.0, "unit": "C", "ageMs": 300},
                    "vram": {"state": "fresh", "value": 1986064384.0, "unit": "B", "ageMs": 300},
                    "vramTotal": {"state": "fresh", "value": 10737418240.0, "unit": "B", "ageMs": 300},
                    "ram": {"state": "fresh", "value": 10905247744.0, "unit": "B", "ageMs": 200},
                    "ramTotal": {"state": "fresh", "value": 34140184576.0, "unit": "B", "ageMs": 200},
                    "gpuPower": {"state": "fresh", "value": 43.481, "unit": "W", "ageMs": 300},
                    "gpuClock": {"state": "fresh", "value": 675.0, "unit": "MHz", "ageMs": 300},
                    "fan1": {"state": "missing"},
                    "fan2": {"state": "missing"},
                    "fan3": {"state": "missing"},
                    "fan4": {"state": "missing"},
                    "nvme": {"state": "missing"},
                    "gaming": {"state": "missing"}
                }
            }
        })],
        "mode" => vec![json!({
            "event": "done",
            "data": status_data(request["mode"].as_str().unwrap_or("ECO"))
        })],
        "cancel" => vec![json!({
            "event": "done",
            "data": status_data("ECO")
        })],
        "ask" => {
            let text = request["text"].as_str().unwrap_or("");
            if text.contains("stream") {
                vec![
                    json!({"event": "start", "data": {"kind": "local_chat", "model": "Qwen3.5-4B", "provider":"llama.cpp","warm":true,"historyPairs":2,"contextBytes": 120}}),
                    json!({"event": "delta", "data": {"text": "Die Grafikkarte "}}),
                    json!({"event": "delta", "data": {"text": "liegt bei 46 °C."}}),
                    json!({"event": "done", "data": {"kind": "local_chat", "trusted": false}}),
                ]
            } else if text.contains("privacy") {
                vec![json!({
                    "event": "error",
                    "data": {"code": "privacy_denied", "message": "Anfrage nicht freigegeben."}
                })]
            } else {
                vec![
                    json!({"event": "delta", "data": {"text": "CPU 34 %."}}),
                    json!({"event": "done", "data": {"kind": "deterministic"}}),
                ]
            }
        }
        _ => vec![json!({
            "event": "error",
            "data": {"code": "bad_request", "message": "unbekannte Operation"}
        })],
    }
}

fn mock_app(script: Script) -> Router {
    let config = base_config(mock_jarvis_config());
    let jarvis_config = config.jarvis.clone();
    let bridge = JarvisBridge::with_spawner(
        jarvis_config,
        Arc::new(move || {
            let (tx, rx) = mpsc::channel();
            Ok((
                Box::new(MockChild {
                    tx,
                    script: script.clone(),
                }) as Box<dyn JarvisChild>,
                rx,
            ))
        }),
    );
    build_router_with_jarvis(config, bridge).unwrap()
}

fn default_app() -> Router {
    mock_app(Arc::new(|request| default_script(&request)))
}

fn request(method: Method, uri: &str, body: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, "Bearer test-token");
    if body.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    builder
        .body(match body {
            Some(body) => Body::from(body.to_string()),
            None => Body::empty(),
        })
        .unwrap()
}

async fn text(response: axum::response::Response) -> String {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn parse_sse(body: &str) -> Vec<Value> {
    body.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
        .filter(|data| !data.is_empty())
        .map(|data| serde_json::from_str::<Value>(data).unwrap())
        .collect()
}

fn assert_envelope(value: &Value, expected_type: &str, expected_id: &str) {
    assert_eq!(value["proto"], contract::PROTO);
    assert_eq!(value["type"], expected_type);
    assert_eq!(value["id"], expected_id);
    assert_eq!(value["source"], "evolution-gateway");
    assert!(value["ts"].as_u64().unwrap() > 0);
    assert!(value["data"].is_object());
}

#[tokio::test]
async fn capabilities_and_diagnostics_follow_contract() {
    let app = build_router(base_config(JarvisConfig::default())).unwrap();
    let response = app
        .clone()
        .oneshot(request(Method::GET, "/v1/capabilities", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = text(response).await;
    let value: Value = serde_json::from_str(&body).unwrap();
    assert_envelope(&value, "capabilities", value["id"].as_str().unwrap());
    assert_eq!(value["data"]["contract"], contract::PROTO);
    let capabilities = value["data"]["capabilities"].as_array().unwrap();
    assert!(capabilities.iter().any(|item| item == "contract.v1"));
    assert!(capabilities.iter().any(|item| item == "jarvis.adapter"));
    let components = value["data"]["components"].as_array().unwrap();
    assert!(components
        .iter()
        .any(|item| item["component"] == "ferrum-jarvis" && item["configured"] == false));

    let response = app
        .oneshot(request(Method::GET, "/v1/diagnostics", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let value: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_envelope(&value, "diagnostics", value["id"].as_str().unwrap());
    assert_eq!(value["data"]["jarvis"]["configured"], false);
    assert_eq!(value["data"]["telemetry"]["liveSource"], false);
}

#[tokio::test]
async fn jarvis_status_reports_disabled_without_spawning() {
    let app = build_router(base_config(JarvisConfig::default())).unwrap();
    let response = app
        .clone()
        .oneshot(request(Method::GET, "/v1/jarvis/status", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let value: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_envelope(&value, "component.status", value["id"].as_str().unwrap());
    assert_eq!(value["data"]["component"], "ferrum-jarvis");
    assert_eq!(value["data"]["configured"], false);
    assert_eq!(value["data"]["connection"], "disconnected");

    let response = app
        .oneshot(request(Method::GET, "/v1/jarvis/capabilities", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let value: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_envelope(&value, "error", value["id"].as_str().unwrap());
    assert_eq!(value["data"]["code"], "jarvis_unavailable");
    assert_eq!(value["data"]["retryable"], true);
}

#[tokio::test]
async fn jarvis_status_and_capabilities_use_mock_brain() {
    let app = default_app();
    let response = app
        .clone()
        .oneshot(request(Method::GET, "/v1/jarvis/status", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let value: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_envelope(&value, "component.status", value["id"].as_str().unwrap());
    assert_eq!(value["data"]["component"], "ferrum-jarvis");
    assert_eq!(value["data"]["connection"], "connected");
    assert_eq!(value["data"]["configured"], true);
    assert_eq!(value["data"]["protocol"], "e01b-stdio/1");
    assert_eq!(value["data"]["fields"]["mode"], "ECO");

    let response = app
        .oneshot(request(Method::GET, "/v1/jarvis/capabilities", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let value: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_envelope(&value, "capabilities", value["id"].as_str().unwrap());
    assert_eq!(value["data"]["component"], "ferrum-jarvis");
    let capabilities = value["data"]["capabilities"].as_array().unwrap();
    for expected in ["jarvis.stream", "jarvis.cancel", "jarvis.telemetry", "jarvis.modes"] {
        assert!(capabilities.iter().any(|item| item == expected), "{expected}");
    }
    assert_eq!(value["data"]["registry"][0]["name"], "system.status");
    assert_eq!(value["data"]["registry"][0]["access"], "read");
}

#[tokio::test]
async fn jarvis_ask_streams_contract_events_in_order() {
    let app = default_app();
    let response = app
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/ask",
            Some(r#"{"text":"bitte stream","requestId":"turn-7"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers()[header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .starts_with("text/event-stream"));
    let events = parse_sse(&text(response).await);
    let types: Vec<&str> = events
        .iter()
        .map(|event| event["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        types,
        vec![
            "assistant.state",
            "assistant.state",
            "assistant.delta",
            "assistant.delta",
            "assistant.done"
        ]
    );
    for event in &events {
        assert_eq!(event["proto"], contract::PROTO);
        assert_eq!(event["id"], "turn-7");
        assert_eq!(event["source"], "evolution-gateway");
    }
    assert_eq!(events[0]["data"]["state"], "thinking");
    assert_eq!(events[0]["data"]["phase"], "THINKING");
    assert_eq!(events[0]["data"]["provider"], "llama.cpp");
    assert_eq!(events[0]["data"]["model"], "Qwen3.5-4B");
    assert_eq!(events[0]["data"]["historyPairs"], 2);
    assert_eq!(events[0]["data"]["warm"], true);
    assert!(events[0]["data"]["turn"].is_u64());
    assert_eq!(events[1]["data"]["phase"], "RESPONDING");
    assert_eq!(events[1]["data"]["state"], "speaking");
    assert_eq!(events[2]["data"]["text"], "Die Grafikkarte ");
    assert_eq!(events[3]["data"]["text"], "liegt bei 46 °C.");
    assert_eq!(events[4]["data"]["text"], "Die Grafikkarte liegt bei 46 °C.");
    assert_eq!(events[4]["data"]["kind"], "local_chat");
    assert_eq!(events[4]["data"]["trusted"], false);
}

#[tokio::test]
async fn jarvis_ask_deterministic_without_start_emits_speaking() {
    let app = default_app();
    let response = app
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/ask",
            Some(r#"{"text":"Systemdaten","requestId":"turn-8"}"#),
        ))
        .await
        .unwrap();
    let events = parse_sse(&text(response).await);
    let types: Vec<&str> = events
        .iter()
        .map(|event| event["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        types,
        vec!["assistant.state", "assistant.delta", "assistant.done"]
    );
    assert_eq!(events[0]["data"]["state"], "speaking");
    assert_eq!(events[1]["data"]["text"], "CPU 34 %.");
    assert_eq!(events[2]["data"]["kind"], "deterministic");
}

#[tokio::test]
async fn jarvis_privacy_error_is_mapped() {
    let app = default_app();
    let response = app
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/ask",
            Some(r#"{"text":"bitte privacy","requestId":"turn-9"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let events = parse_sse(&text(response).await);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["type"], "assistant.error");
    assert_eq!(events[0]["data"]["code"], "privacy_denied");
    assert_eq!(events[0]["data"]["retryable"], false);
}

#[tokio::test]
async fn jarvis_ask_non_streaming_returns_done_envelope() {
    let app = default_app();
    let response = app
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/ask",
            Some(r#"{"text":"bitte stream","stream":false,"requestId":"turn-10"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let value: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_envelope(&value, "assistant.done", "turn-10");
    assert_eq!(value["data"]["text"], "Die Grafikkarte liegt bei 46 °C.");
}

#[tokio::test]
async fn jarvis_mode_cancel_and_telemetry() {
    let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_for_script = seen.clone();
    let app = mock_app(Arc::new(move |request| {
        seen_for_script.lock().unwrap().push(request.clone());
        default_script(&request)
    }));

    let response = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/mode",
            Some(r#"{"mode":"GAMING"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let value: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_envelope(&value, "component.status", value["id"].as_str().unwrap());
    assert_eq!(value["data"]["fields"]["mode"], "GAMING");

    let response = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/cancel",
            Some(r#"{"target":42}"#),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let response = app
        .clone()
        .oneshot(request(Method::GET, "/v1/jarvis/telemetry", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let value: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_envelope(&value, "telemetry.snapshot", value["id"].as_str().unwrap());
    let data = &value["data"];
    assert_eq!(data["schema"], "ferrum.telemetry.snapshot.v1");
    assert_eq!(data["source"], "ferrum-core");
    assert_eq!(data["trust"], "j04sig2-signed");
    assert_eq!(data["live"], true);
    assert_eq!(data["observedAt"], 1797176216863u64);
    assert_eq!(data["staleAfterMs"], 5000);
    assert!((data["values"]["cpuLoadPct"].as_f64().unwrap() - 12.5).abs() < 1e-9);
    assert!((data["values"]["gpuTempC"].as_f64().unwrap() - 48.0).abs() < 1e-9);
    assert!((data["values"]["ramUsedGb"].as_f64().unwrap() - 10.156).abs() < 0.01);
    assert!(data["values"].get("cpuTempC").is_none());
    assert_eq!(data["readings"]["cpuTemp"]["state"], "missing");
    assert_eq!(data["readings"]["cpu"]["state"], "fresh");
    assert_eq!(data["availability"]["fresh"], 9);
    assert_eq!(data["availability"]["missing"], 7);
    assert_eq!(data["availability"]["stale"], 0);
    assert_eq!(data["detail"]["source"]["trust"], "J04SIG2");

    let recorded = seen.lock().unwrap().clone();
    assert!(recorded.iter().any(|item| item["op"] == "mode" && item["mode"] == "GAMING"));
    assert!(recorded.iter().any(|item| item["op"] == "cancel" && item["target"] == 42));
}

#[tokio::test]
async fn jarvis_telemetry_marks_stale_and_invalid_fields() {
    let app = mock_app(Arc::new(|request| {
        if request["op"] == "telemetry" {
            vec![json!({
                "event": "done",
                "data": {
                    "source": {
                        "source": "Ferrum Core",
                        "trust": "J04SIG2",
                        "profile": "eco",
                        "checkedMs": 1797176216863u64
                    },
                    "values": {
                        "cpu": {"state": "stale", "ageMs": 900, "unit": "%"},
                        "gpu": {"state": "fresh", "value": 20.0, "unit": "%", "ageMs": 400},
                        "cpuTemp": {"state": "invalid"}
                    }
                }
            })]
        } else {
            default_script(&request)
        }
    }));
    let response = app
        .oneshot(request(Method::GET, "/v1/jarvis/telemetry", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let value: Value = serde_json::from_str(&text(response).await).unwrap();
    let data = &value["data"];
    assert_eq!(data["live"], true);
    assert_eq!(data["staleAfterMs"], 12000);
    assert!(data["values"].get("cpuLoadPct").is_none());
    assert_eq!(data["values"]["gpuLoadPct"], 20.0);
    assert_eq!(data["readings"]["cpu"]["state"], "stale");
    assert_eq!(data["readings"]["cpuTemp"]["state"], "invalid");
    assert_eq!(data["availability"]["fresh"], 1);
    assert_eq!(data["availability"]["stale"], 1);
    assert_eq!(data["availability"]["invalid"], 1);
    assert!(data["availability"]["missing"].as_u64().unwrap() >= 13);
}

#[tokio::test]
async fn jarvis_telemetry_without_fresh_values_is_not_live() {
    let app = mock_app(Arc::new(|request| {
        if request["op"] == "telemetry" {
            vec![json!({
                "event": "done",
                "data": {
                    "source": {"source": "Ferrum Core", "trust": "J04SIG2", "profile": "normal"},
                    "values": {"cpu": {"state": "stale", "ageMs": 900}}
                }
            })]
        } else {
            default_script(&request)
        }
    }));
    let response = app
        .oneshot(request(Method::GET, "/v1/jarvis/telemetry", None))
        .await
        .unwrap();
    let value: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(value["data"]["live"], false);
    assert!(value["data"]["values"].as_object().unwrap().is_empty());
    assert_eq!(value["data"]["availability"]["fresh"], 0);
}

#[tokio::test]
async fn spawn_failure_becomes_jarvis_error_event() {
    let config = base_config(mock_jarvis_config());
    let jarvis_config = config.jarvis.clone();
    let bridge = JarvisBridge::with_spawner(
        jarvis_config,
        Arc::new(|| Err("JARVIS-Binary nicht gefunden".to_string())),
    );
    let app = build_router_with_jarvis(config, bridge).unwrap();
    let response = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/ask",
            Some(r#"{"text":"Hallo","requestId":"turn-11"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let events = parse_sse(&text(response).await);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["type"], "assistant.error");
    assert_eq!(events[0]["data"]["code"], "jarvis_unavailable");

    let response = app
        .oneshot(request(Method::GET, "/v1/jarvis/status", None))
        .await
        .unwrap();
    let value: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(value["data"]["connection"], "disconnected");
    assert!(value["data"]["detail"]
        .as_str()
        .unwrap()
        .contains("nicht gefunden"));
}

#[test]
fn contract_file_and_vectors_are_consistent() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let contract_path = manifest.join("../../../contracts/ferrum.integration.v1.json");
    let vectors_path = manifest.join("../../../contracts/test-vectors/v1_vectors.json");
    let contract: Value =
        serde_json::from_str(&std::fs::read_to_string(&contract_path).unwrap()).unwrap();
    let vectors: Value =
        serde_json::from_str(&std::fs::read_to_string(&vectors_path).unwrap()).unwrap();
    assert_eq!(contract["proto"], contract::PROTO);
    assert_eq!(contract["contract_version"], contract::CONTRACT_VERSION);
    assert!(contract["message_types"].get("diagnostics").is_some());
    let message_types = contract["message_types"].as_object().unwrap();
    let errors = contract["errors"].as_object().unwrap();
    for vector in vectors["vectors"].as_array().unwrap() {
        if let Some(expected) = vector.get("expected") {
            let expected_type = expected["type"]
                .as_str()
                .or_else(|| expected["events"][0]["type"].as_str());
            if let Some(kind) = expected_type {
                assert!(
                    message_types.contains_key(kind),
                    "vector {} uses unknown type {kind}",
                    vector["id"]
                );
            }
        }
        if let Some(expected) = vector.get("expected") {
            if let Some(events) = expected["events"].as_array() {
                for event in events {
                    let kind = event["type"].as_str().unwrap();
                    assert!(message_types.contains_key(kind));
                    if kind == "assistant.error" {
                        let code = event["data"]["code"].as_str().unwrap();
                        assert!(errors.contains_key(code), "unknown error code {code}");
                    }
                }
            }
        }
        if let Some(expected_error) = vector.get("expected_error").and_then(Value::as_str) {
            assert!(errors.contains_key(expected_error), "unknown error {expected_error}");
        }
    }
}

#[tokio::test]
async fn jarvis_diagnostics_and_routing_metadata_passthrough() {
    let app = mock_app(Arc::new(|req| match req["op"].as_str().unwrap_or("") {
        "diagnostics" => vec![json!({
            "event": "done",
            "data": {
                "phase": "E03A",
                "mode": "HYBRID",
                "policy": "balanced",
                "warmLocal": false,
                "availableRamMb": 14336,
                "providers": [
                    {"id": "native-rust", "available": true},
                    {"id": "local-qwen", "available": true},
                    {"id": "fcc-nemotron", "available": false, "errorCount": 1}
                ],
                "routing": {
                    "totalTurns": 4,
                    "fallbackCount": 1,
                    "errorCount": 0,
                    "recent": [
                        {"turnId": 4, "path": "local_model", "fallbackUsed": true, "latencyMs": 320}
                    ]
                }
            }
        })],
        "ask" => vec![
            json!({
                "event": "start",
                "data": {
                    "kind": "local_chat",
                    "provider": "llama.cpp",
                    "model": "Qwen3.5-4B",
                    "warm": true,
                    "historyPairs": 1,
                    "routing": {
                        "path": "local_model",
                        "reasonCode": "followup_keeps_local_history",
                        "reason": "Zusammenhängende Folgefrage bleibt lokal."
                    }
                }
            }),
            json!({"event": "delta", "data": {"text": "Phobos und Deimos."}}),
            json!({
                "event": "done",
                "data": {
                    "kind": "local_chat",
                    "provider": "llama.cpp",
                    "model": "Qwen3.5-4B",
                    "trusted": false,
                    "routing": {
                        "path": "local_model",
                        "pathLabel": "Qwen lokal",
                        "reasonCode": "followup_keeps_local_history",
                        "reason": "Zusammenhängende Folgefrage bleibt lokal.",
                        "latencyMs": 412,
                        "firstTokenMs": 180,
                        "fallbackUsed": false
                    }
                }
            }),
        ],
        _ => default_script(&req),
    }));

    // 1. Direct /v1/jarvis/diagnostics returns structured E03A diagnostics envelope
    let resp = app
        .clone()
        .oneshot(request(Method::GET, "/v1/jarvis/diagnostics", None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let diag: Value = serde_json::from_str(&text(resp).await).unwrap();
    assert_envelope(&diag, "diagnostics", diag["id"].as_str().unwrap());
    assert_eq!(diag["data"]["phase"], "E03A");
    assert_eq!(diag["data"]["mode"], "HYBRID");
    assert_eq!(diag["data"]["routing"]["totalTurns"], 4);
    assert_eq!(diag["data"]["routing"]["fallbackCount"], 1);

    // 2. Gateway /v1/diagnostics embeds live JARVIS adaptive diagnostics
    let resp = app
        .clone()
        .oneshot(request(Method::GET, "/v1/diagnostics", None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let gw_diag: Value = serde_json::from_str(&text(resp).await).unwrap();
    assert_eq!(gw_diag["data"]["jarvis"]["adaptive"]["phase"], "E03A");
    assert_eq!(
        gw_diag["data"]["jarvis"]["adaptive"]["routing"]["totalTurns"],
        4
    );

    // 3. Streaming /v1/jarvis/ask forwards routing metadata on assistant.state and assistant.done
    let resp = app
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/ask",
            Some(r#"{"text":"Und wie heißen seine Monde?","requestId":"e03a-turn-1"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let events = parse_sse(&text(resp).await);
    assert_eq!(
        events[0]["data"]["routing"]["reasonCode"],
        "followup_keeps_local_history"
    );
    let done = events.last().unwrap();
    assert_eq!(done["type"], "assistant.done");
    assert_eq!(done["data"]["routing"]["path"], "local_model");
    assert_eq!(done["data"]["routing"]["latencyMs"], 412);
    assert_eq!(done["data"]["routing"]["firstTokenMs"], 180);
}
