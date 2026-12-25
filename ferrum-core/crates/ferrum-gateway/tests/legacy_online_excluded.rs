//! Regression: the legacy online path (`external`, `allow_fcc`) is not part of this build.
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


type Seen = Arc<Mutex<Vec<Value>>>;

fn recording() -> (Seen, Script) {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let inner = seen.clone();
    let script: Script = Arc::new(move |request| {
        inner.lock().unwrap().push(request);
        vec![json!({"event": "done", "data": {}})]
    });
    (seen, script)
}

#[tokio::test]
async fn external_opt_in_is_refused_and_never_reaches_the_brain() {
    for extra in [
        r#""external":true"#,
        r#""external":true,"allow_cloud_context":true"#,
        r#""external":true,"stream":false"#,
        r#""external":true,"preview":true"#,
        r#""external":true,"voice":true"#,
    ] {
        let (seen, script) = recording();
        let body = format!(r#"{{"text":"Was ist ein Mutex?",{extra}}}"#);
        let response = mock_app(script)
            .oneshot(request(Method::POST, "/v1/jarvis/ask", Some(&body)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{extra}");
        let seen = seen.lock().unwrap();
        assert!(
            seen.iter().all(|r| r["op"] != "ask" && r.get("external").is_none()),
            "{extra}: {seen:?}"
        );
    }
}

#[test]
fn the_bridge_cannot_send_an_external_turn() {
    let (seen, script) = recording();
    let config = JarvisConfig {
        enabled: true,
        binary: Some(PathBuf::from("mock-jarvis")),
        personal: false,
        allow_fcc: false,
        identity_mode: IdentityMode::Legacy,
    };
    let bridge = JarvisBridge::with_spawner(
        config,
        Arc::new(move || {
            let (tx, rx) = mpsc::channel();
            Ok((
                Box::new(MockChild { tx, script: script.clone() }) as Box<dyn JarvisChild>,
                rx,
            ))
        }),
    );
    assert!(bridge.ask("Was ist ein Mutex?", true).is_err());
    assert!(seen.lock().unwrap().iter().all(|r| r.get("external").is_none()));
}

#[test]
fn a_configuration_that_enables_the_legacy_path_is_refused() {
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/ferrum-gateway.example.toml");
    let text = std::fs::read_to_string(example).unwrap();
    assert!(text.contains("allow_fcc = false"));
    let path = std::env::temp_dir().join(format!("ferrum-legacy-online-{}.toml", std::process::id()));
    std::fs::write(&path, text.replace("allow_fcc = false", "allow_fcc = true")).unwrap();
    let result = Config::load(&path);
    let _ = std::fs::remove_file(&path);
    let message = match result {
        Ok(_) => panic!("allow_fcc = true must be refused"),
        Err(error) => error.to_string(),
    };
    assert!(message.contains("legacy online path"), "{message}");
}
