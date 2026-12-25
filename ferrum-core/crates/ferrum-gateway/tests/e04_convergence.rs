//! E04 convergence test at the gateway boundary:
//! the voice channel never carries an external opt-in and forwards separate
//! speech/displayText plus E03A routing metadata to the UI/voice clients.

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
    build_router_with_jarvis,
    config::{Config, ProviderSpec},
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

fn mock_app(script: Script) -> Router {
    let config = Config::for_test(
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
    let mut config = config;
    config.jarvis = JarvisConfig {
        enabled: true,
        binary: Some(PathBuf::from("mock-jarvis")),
        personal: false,
        allow_fcc: false,
        identity_mode: IdentityMode::Legacy,
    };
    let bridge = JarvisBridge::with_spawner(
        config.jarvis.clone(),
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

#[tokio::test]
async fn e04_voice_turn_stays_local_and_forwards_speech_and_display_text() {
    // Single-test binary: setting the modern E04/E03A lab env only affects this process.
    std::env::set_var("FERRUM_BRAIN_LAB", "3");

    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_script = seen.clone();
    let app = mock_app(Arc::new(move |req| {
        seen_script.lock().unwrap().push(req.clone());
        match req["op"].as_str().unwrap_or("") {
            "status" | "hello" => vec![json!({"event": "done", "data": {
                "protocol": "e01b-stdio/1", "connected": true, "mode": "HYBRID",
                "active": null, "state": "ready", "personalOptIn": false, "fccOptIn": false
            }})],
            "ask" => vec![
                json!({
                    "event": "start",
                    "data": {
                        "kind": "knowledge",
                        "provider": "ferrum-jarvis",
                        "model": "project-knowledge",
                        "routing": {
                            "path": "project_knowledge",
                            "pathLabel": "FERRUM · Projektwissen",
                            "reasonCode": "project_fact"
                        }
                    }
                }),
                json!({"event": "delta", "data": {"text": "Wir arbeiten an FERRUM Evolution in Phase E04."}}),
                json!({
                    "event": "done",
                    "data": {
                        "kind": "knowledge",
                        "provider": "ferrum-jarvis",
                        "speech": "Wir arbeiten an FERRUM Evolution in Phase E04.",
                        "displayText": "Wir arbeiten an FERRUM Evolution in Phase E04. Lokaler Git-Stand abc1234.",
                        "trusted": false,
                        "routing": {
                            "path": "project_knowledge",
                            "pathLabel": "FERRUM · Projektwissen",
                            "reasonCode": "project_fact",
                            "latencyMs": 2,
                            "firstTokenMs": 2,
                            "fallbackUsed": false
                        }
                    }
                }),
            ],
            _ => vec![json!({"event": "done", "data": {}})],
        }
    }));

    // Voice plus external opt-in is rejected before any JARVIS request.
    let rejected = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/ask",
            Some(r#"{"text":"Woran arbeiten wir momentan?","requestId":"e04-turn-0","voice":true,"external":true,"stream":true}"#),
        ))
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    assert!(seen.lock().unwrap().iter().all(|r| r["op"] != "ask"));

    // Plain voice turn stays local; gateway forwards speech and displayText separately.
    let resp = app
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/ask",
            Some(r#"{"text":"Woran arbeiten wir momentan?","requestId":"e04-turn-1","voice":true,"stream":true}"#),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let events = parse_sse(&text(resp).await);
    assert_eq!(
        events[0]["data"]["routing"]["pathLabel"],
        "FERRUM · Projektwissen"
    );
    let done = events.last().unwrap();
    assert_eq!(done["type"], "assistant.done");
    assert_eq!(
        done["data"]["speech"],
        "Wir arbeiten an FERRUM Evolution in Phase E04."
    );
    assert_eq!(
        done["data"]["displayText"],
        "Wir arbeiten an FERRUM Evolution in Phase E04. Lokaler Git-Stand abc1234."
    );
    assert_ne!(done["data"]["speech"], done["data"]["displayText"]);
    assert_eq!(done["data"]["routing"]["latencyMs"], 2);
    assert_eq!(done["data"]["routing"]["fallbackUsed"], false);

    let asks: Vec<Value> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r["op"] == "ask")
        .cloned()
        .collect();
    assert_eq!(asks.len(), 1);
    assert_eq!(asks[0]["text"], "Woran arbeiten wir momentan?");
    assert_eq!(asks[0]["voice"], true);
    assert!(
        asks[0].get("external").is_none(),
        "voice request must not carry external opt-in: {}",
        asks[0]
    );
}
