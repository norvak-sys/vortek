//! CA07-G1-B offline regression tests for Gateway identity, dispatch and cleanup.

use std::{
    io,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::{self, Sender},
        Arc, Barrier, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use axum::{
    body::Body,
    http::{header, Method, Request, StatusCode},
    Router,
};
use ferrum_gateway::{
    build_router_with_jarvis,
    config::{Config, ProviderSpec},
    jarvis::{IdentityMode, JarvisBridge, JarvisChild, JarvisConfig, JarvisEvent},
    providers::mock::MockBehavior,
};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

type Behavior = Arc<dyn Fn(&Value) -> Vec<Value> + Send + Sync>;

struct FakeState {
    spawns: AtomicU32,
    writes: Mutex<Vec<Value>>,
    cv: Condvar,
    lines_tx: Mutex<Option<Sender<String>>>,
    behavior: Mutex<Behavior>,
    fail_write: AtomicBool,
}

impl FakeState {
    fn new(behavior: Behavior) -> Arc<Self> {
        Arc::new(Self {
            spawns: AtomicU32::new(0),
            writes: Mutex::new(Vec::new()),
            cv: Condvar::new(),
            lines_tx: Mutex::new(None),
            behavior: Mutex::new(behavior),
            fail_write: AtomicBool::new(false),
        })
    }

    fn spawner(self: &Arc<Self>) -> Arc<ferrum_gateway::jarvis::Spawner> {
        let fake = self.clone();
        Arc::new(move || {
            fake.spawns.fetch_add(1, Ordering::SeqCst);
            let (tx, rx) = mpsc::channel::<String>();
            *fake.lines_tx.lock().unwrap() = Some(tx);
            Ok((
                Box::new(FakeChild { fake: fake.clone() }) as Box<dyn JarvisChild>,
                rx,
            ))
        })
    }

    fn close_stdout(&self) {
        let _ = self.lines_tx.lock().unwrap().take();
    }

    fn writes_snapshot(&self) -> Vec<Value> {
        self.writes.lock().unwrap().clone()
    }

    fn wait_writes(&self, count: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut guard = self.writes.lock().unwrap();
        while guard.len() < count {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let (next, result) = self.cv.wait_timeout(guard, remaining).unwrap();
            guard = next;
            if result.timed_out() && guard.len() < count {
                return false;
            }
        }
        true
    }

    fn cancel_count(&self, target: u32) -> usize {
        self.writes
            .lock()
            .unwrap()
            .iter()
            .filter(|value| value["op"] == "cancel" && value["target"] == target)
            .count()
    }
}

struct FakeChild {
    fake: Arc<FakeState>,
}

impl JarvisChild for FakeChild {
    fn write_line(&mut self, line: &str) -> io::Result<()> {
        let request: Value = serde_json::from_str(line)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        self.fake.writes.lock().unwrap().push(request.clone());
        self.fake.cv.notify_all();
        if self.fake.fail_write.load(Ordering::SeqCst) {
            return Err(io::Error::other("injected partial write"));
        }
        let events = {
            let behavior = self.fake.behavior.lock().unwrap().clone();
            behavior(&request)
        };
        if let Some(tx) = self.fake.lines_tx.lock().unwrap().clone() {
            for event in events {
                if let Some(raw) = event.get("raw").and_then(Value::as_str) {
                    let _ = tx.send(raw.to_string());
                    continue;
                }
                let line = json!({
                    "id": request.get("id").cloned().unwrap_or(json!(0)),
                    "event": event["event"],
                    "data": event["data"]
                })
                .to_string();
                let _ = tx.send(line);
            }
        }
        Ok(())
    }

    fn kill(&mut self) {}
}

fn normal_behavior(request: &Value) -> Vec<Value> {
    match request["op"].as_str().unwrap_or("") {
        "ask" => vec![
            json!({"event": "start", "data": {"kind": "local_chat", "provider": "llama.cpp", "model": "test"}}),
            json!({"event": "delta", "data": {"text": "ok"}}),
            json!({"event": "done", "data": {"kind": "local_chat", "trusted": false}}),
        ],
        "cancel" => vec![json!({"event": "done", "data": {"connected": true, "active": null}} )],
        _ => vec![json!({"event": "done", "data": {
            "protocol": "e01b-stdio/1", "connected": true, "mode": "ECO",
            "active": null, "state": "ready"
        }})],
    }
}

fn config(mode: IdentityMode) -> Config {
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
    config.jarvis = JarvisConfig {
        enabled: true,
        binary: Some(PathBuf::from("mock-jarvis")),
        personal: false,
        allow_fcc: false,
        identity_mode: mode,
    };
    config
}

fn app_with_fake(mode: IdentityMode, fake: &Arc<FakeState>) -> (Router, JarvisBridge) {
    let bridge = JarvisBridge::with_spawner(config(mode).jarvis.clone(), fake.spawner());
    let app = build_router_with_jarvis(config(mode), bridge.clone()).unwrap();
    (app, bridge)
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

fn wait_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while !predicate() {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
    true
}

fn assert_instance_id(value: &Value) -> String {
    let text = value.as_str().expect("instance id string");
    assert_eq!(text.len(), 32, "instance id must be 32 hex chars: {text}");
    assert!(text
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)));
    text.to_string()
}

#[tokio::test]
async fn identity_capabilities_health_diagnostics_and_no_spawn_probe() {
    let fake = FakeState::new(Arc::new(normal_behavior));
    let (app, bridge) = app_with_fake(IdentityMode::Strict, &fake);
    let response = app
        .clone()
        .oneshot(request(Method::GET, "/health", None))
        .await
        .unwrap();
    let health: Value = serde_json::from_str(&text(response).await).unwrap();
    let gateway_id = assert_instance_id(&health["gatewayInstanceId"]);
    assert_eq!(health["identityMode"], "strict");
    assert_eq!(gateway_id, bridge.gateway_instance_id());

    let response = app
        .clone()
        .oneshot(request(Method::GET, "/v1/capabilities", None))
        .await
        .unwrap();
    let capabilities: Value = serde_json::from_str(&text(response).await).unwrap();
    let list = capabilities["data"]["capabilities"].as_array().unwrap();
    assert!(list.iter().any(|item| item == "identity.v1"));
    assert!(list.iter().any(|item| item == "probe.nospawn"));
    assert_eq!(capabilities["data"]["gatewayInstanceId"], gateway_id);

    let response = app
        .clone()
        .oneshot(request(Method::GET, "/v1/jarvis/status?probe=1", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let probe: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(probe["data"]["connection"], "idle");
    assert!(probe["data"]["jarvisInstanceId"].is_null());
    assert!(probe["data"]["active"].is_null());
    assert_eq!(probe["data"]["gatewayInstanceId"], gateway_id);
    assert_eq!(probe["data"]["asksStarted"], 0);
    assert_eq!(fake.spawns.load(Ordering::SeqCst), 0);

    let response = app
        .clone()
        .oneshot(request(Method::GET, "/v1/diagnostics", None))
        .await
        .unwrap();
    let diagnostics: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(diagnostics["data"]["gatewayInstanceId"], gateway_id);
    assert_eq!(diagnostics["data"]["jarvis"]["cleanup"]["overflow"], false);
    assert_eq!(diagnostics["data"]["jarvis"]["asksStarted"], 0);

    // A second instance has a different gateway identity.
    let (_, other_bridge) = app_with_fake(IdentityMode::Strict, &fake);
    assert_ne!(other_bridge.gateway_instance_id(), gateway_id);
}

#[tokio::test]
async fn streaming_turn_events_share_consistent_identity_and_child_restart_changes_it() {
    let fake = FakeState::new(Arc::new(|request: &Value| {
        if request["op"] == "ask" && request["text"] == "keep-alive" {
            Vec::new()
        } else {
            normal_behavior(request)
        }
    }));
    let (app, bridge) = app_with_fake(IdentityMode::Strict, &fake);
    let response = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/ask",
            Some(r#"{"text":"bitte stream","requestId":"turn-id-1"}"#),
        ))
        .await
        .unwrap();
    let events = parse_sse(&text(response).await);
    assert_eq!(events.len(), 4);
    let gateway_id = bridge.gateway_instance_id().to_string();
    let child_id = assert_instance_id(&events[0]["data"]["turnRef"]["jarvisInstanceId"]);
    for event in &events {
        let reference = &event["data"]["turnRef"];
        assert_eq!(reference["gatewayInstanceId"], gateway_id);
        assert_eq!(reference["jarvisInstanceId"], child_id);
        assert!(reference["turn"].as_u64().unwrap() >= 1);
        assert_eq!(reference["askSeq"], 1);
    }
    assert_eq!(events[0]["data"]["turn"], events[0]["data"]["turnRef"]["turn"]);
    assert_eq!(bridge.asks_started(), 1);
    assert_eq!(bridge.current_jarvis_instance_id().as_deref(), Some(child_id.as_str()));

    // Existing child probe must not spawn a second child.
    let response = app
        .clone()
        .oneshot(request(Method::GET, "/v1/jarvis/status?probe=1", None))
        .await
        .unwrap();
    let probe: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(probe["data"]["jarvisInstanceId"], child_id);
    assert_eq!(probe["data"]["asksStarted"], 1);
    assert_eq!(fake.spawns.load(Ordering::SeqCst), 1);

    // Child restart => new jarvisInstanceId, same gatewayInstanceId.
    // Keep one active turn so the manager observes the child EOF.
    let keep = bridge.ask("keep-alive", false).unwrap();
    assert!(wait_until(
        || fake
            .writes_snapshot()
            .iter()
            .any(|item| item["op"] == "ask" && item["text"] == "keep-alive"),
        Duration::from_secs(2)
    ));
    fake.close_stdout();
    assert!(wait_until(
        || bridge.current_jarvis_instance_id().is_none(),
        Duration::from_secs(2)
    ));
    drop(keep);
    let response = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/ask",
            Some(r#"{"text":"nach neustart","requestId":"turn-id-2"}"#),
        ))
        .await
        .unwrap();
    let events = parse_sse(&text(response).await);
    let new_child_id = assert_instance_id(&events[0]["data"]["turnRef"]["jarvisInstanceId"]);
    assert_ne!(new_child_id, child_id);
    assert_eq!(events[0]["data"]["turnRef"]["gatewayInstanceId"], gateway_id);
    assert_eq!(fake.spawns.load(Ordering::SeqCst), 2);
    assert_eq!(bridge.asks_started(), 3);
}

#[tokio::test]
async fn strict_cancel_requires_matching_identity_and_dedups_drop_cleanup() {
    let fake = FakeState::new(Arc::new(|request: &Value| {
        if request["op"] == "ask" {
            Vec::new()
        } else {
            normal_behavior(request)
        }
    }));
    let (app, bridge) = app_with_fake(IdentityMode::Strict, &fake);
    let ask = bridge.ask("keep", false).unwrap();
    let turn = ask.id;
    assert!(fake.wait_writes(1, Duration::from_secs(2)));
    let gateway_id = bridge.gateway_instance_id().to_string();
    let child_id = bridge.current_jarvis_instance_id().unwrap();

    let missing = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/cancel",
            Some(&json!({"target": turn}).to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
    let body: Value = serde_json::from_str(&text(missing).await).unwrap();
    assert_eq!(body["data"]["code"], "identity_required");

    let partial = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/cancel",
            Some(&json!({"target": turn, "gatewayInstanceId": gateway_id}).to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(partial.status(), StatusCode::BAD_REQUEST);
    let body: Value = serde_json::from_str(&text(partial).await).unwrap();
    assert_eq!(body["data"]["code"], "identity_required");

    let invalid_format = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/cancel",
            Some(&json!({
                "target": turn,
                "gatewayInstanceId": "NOT-HEX",
                "jarvisInstanceId": child_id
            })
            .to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(invalid_format.status(), StatusCode::BAD_REQUEST);
    let body: Value = serde_json::from_str(&text(invalid_format).await).unwrap();
    assert_eq!(body["data"]["code"], "identity_required");

    let wrong_gateway = "0".repeat(32);
    let mismatch = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/cancel",
            Some(&json!({
                "target": turn,
                "gatewayInstanceId": wrong_gateway,
                "jarvisInstanceId": child_id
            })
            .to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(mismatch.status(), StatusCode::CONFLICT);
    let body: Value = serde_json::from_str(&text(mismatch).await).unwrap();
    assert_eq!(body["data"]["code"], "identity_mismatch");

    let wrong_jarvis = "f".repeat(32);
    let mismatch = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/cancel",
            Some(&json!({
                "target": turn,
                "gatewayInstanceId": gateway_id,
                "jarvisInstanceId": wrong_jarvis
            })
            .to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(mismatch.status(), StatusCode::CONFLICT);
    let body: Value = serde_json::from_str(&text(mismatch).await).unwrap();
    assert_eq!(body["data"]["code"], "identity_mismatch");
    assert_eq!(fake.writes_snapshot().len(), 1, "no rejected cancel write");

    let accepted = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/cancel",
            Some(&json!({
                "target": turn,
                "gatewayInstanceId": gateway_id,
                "jarvisInstanceId": child_id
            })
            .to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::OK);
    let body: Value = serde_json::from_str(&text(accepted).await).unwrap();
    assert_eq!(body["data"]["cleanup"]["outcome"], "written");
    assert_eq!(body["data"]["gatewayInstanceId"], gateway_id);
    assert_eq!(body["data"]["jarvisInstanceId"], child_id);
    assert!(fake.wait_writes(2, Duration::from_secs(2)));
    assert_eq!(fake.cancel_count(turn), 1);

    drop(ask);
    assert!(wait_until(
        || bridge.cleanup_status()["pending"] == 0
            && bridge.cleanup_status()["total"].as_u64().unwrap() >= 2,
        Duration::from_secs(2)
    ));
    assert_eq!(fake.cancel_count(turn), 1, "Drop must dedup against lifecycle");
}

#[tokio::test]
async fn legacy_cancel_without_ids_keeps_compatibility_and_returns_identity() {
    let fake = FakeState::new(Arc::new(normal_behavior));
    let (app, bridge) = app_with_fake(IdentityMode::Legacy, &fake);
    let response = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/cancel",
            Some(r#"{"target":77}"#),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(body["data"]["identityMode"], "legacy");
    assert_eq!(body["data"]["gatewayInstanceId"], bridge.gateway_instance_id());
    assert_instance_id(&body["data"]["jarvisInstanceId"]);
    assert_eq!(body["data"]["cleanup"]["outcome"], "written");
    assert_eq!(fake.cancel_count(77), 1);
}

#[tokio::test]
async fn stale_cancel_and_drop_after_child_replacement_never_reach_new_child() {
    let fake = FakeState::new(Arc::new(|request: &Value| {
        if request["op"] == "ask" {
            Vec::new()
        } else {
            normal_behavior(request)
        }
    }));
    let (app, bridge) = app_with_fake(IdentityMode::Strict, &fake);
    let old_ask = bridge.ask("old", false).unwrap();
    let old_turn = old_ask.id;
    assert!(fake.wait_writes(1, Duration::from_secs(2)));
    let old_child = bridge.current_jarvis_instance_id().unwrap();
    fake.close_stdout();
    assert!(wait_until(
        || bridge.current_jarvis_instance_id().is_none(),
        Duration::from_secs(2)
    ));
    let new_ask = bridge.ask("new", false).unwrap();
    let new_turn = new_ask.id;
    assert!(fake.wait_writes(2, Duration::from_secs(2)));
    let new_child = bridge.current_jarvis_instance_id().unwrap();
    assert_ne!(old_child, new_child);
    assert_eq!(fake.spawns.load(Ordering::SeqCst), 2);
    let gateway_id = bridge.gateway_instance_id().to_string();

    let response = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/cancel",
            Some(&json!({
                "target": old_turn,
                "gatewayInstanceId": gateway_id,
                "jarvisInstanceId": old_child
            })
            .to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(body["data"]["code"], "identity_mismatch");
    assert_eq!(fake.cancel_count(old_turn), 0);

    drop(old_ask);
    assert!(wait_until(
        || bridge.cleanup_status()["total"].as_u64().unwrap() >= 1,
        Duration::from_secs(2)
    ));
    assert_eq!(fake.cancel_count(old_turn), 0);
    assert_eq!(fake.cancel_count(new_turn), 0);

    // A matching cancel for the new child is written only to the new child.
    let response = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/cancel",
            Some(&json!({
                "target": new_turn,
                "gatewayInstanceId": gateway_id,
                "jarvisInstanceId": new_child
            })
            .to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(fake.cancel_count(new_turn), 1);
    drop(new_ask);
}

#[tokio::test]
async fn spawn_failure_is_not_sent_and_partial_write_is_unknown() {
    // Spawn failure: positively not sent.
    let config = config(IdentityMode::Strict);
    let bridge = JarvisBridge::with_spawner(
        config.jarvis.clone(),
        Arc::new(|| Err("JARVIS-Binary nicht gefunden".to_string())),
    );
    let app = build_router_with_jarvis(config, bridge).unwrap();
    let response = app
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/ask",
            Some(r#"{"text":"Hallo","requestId":"spawn-fail"}"#),
        ))
        .await
        .unwrap();
    let events = parse_sse(&text(response).await);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["type"], "assistant.error");
    assert_eq!(events[0]["data"]["dispatchEvidence"], "not_sent");
    assert_eq!(events[0]["data"]["dispatched"], false);
    assert!(events[0]["data"]["turnRef"].is_null());
    assert_ne!(events[0]["data"]["dispatchEvidence"], "rejected_by_child");

    // Partial write: must stay unknown and must not become rejected_by_child.
    let fake = FakeState::new(Arc::new(normal_behavior));
    fake.fail_write.store(true, Ordering::SeqCst);
    let (app, _bridge) = app_with_fake(IdentityMode::Strict, &fake);
    let response = app
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/ask",
            Some(r#"{"text":"partiell","requestId":"partial"}"#),
        ))
        .await
        .unwrap();
    let events = parse_sse(&text(response).await);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["type"], "assistant.error");
    assert_eq!(events[0]["data"]["dispatchEvidence"], "unknown");
    assert_eq!(events[0]["data"]["dispatched"], true);
    assert_eq!(events[0]["data"]["uncertain"], true);
    assert!(events[0]["data"]["turnRef"].is_object());
    assert_ne!(events[0]["data"]["dispatchEvidence"], "rejected_by_child");
}

#[tokio::test]
async fn malformed_and_id_zero_child_events_are_untrusted_unknown_errors() {
    let fake = FakeState::new(Arc::new(|request: &Value| {
        if request["op"] == "ask" {
            let text = request["text"].as_str().unwrap_or("");
            if text == "malformed" {
                vec![json!({"raw": "{not valid json"})]
            } else {
                vec![json!({"raw": "{\"id\":0,\"event\":\"error\",\"data\":{\"code\":\"bad_id\",\"message\":\"id0\"}}"})]
            }
        } else {
            normal_behavior(request)
        }
    }));
    let (app, _bridge) = app_with_fake(IdentityMode::Strict, &fake);
    for body in [
        r#"{"text":"malformed","requestId":"bad-line"}"#,
        r#"{"text":"idzero","requestId":"bad-id0"}"#,
    ] {
        let response = app
            .clone()
            .oneshot(request(Method::POST, "/v1/jarvis/ask", Some(body)))
            .await
            .unwrap();
        let events = parse_sse(&text(response).await);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["type"], "assistant.error");
        assert_eq!(events[0]["data"]["dispatchEvidence"], "unknown");
        assert_eq!(events[0]["data"]["dispatched"], true);
        assert_eq!(events[0]["data"]["uncertain"], true);
        assert!(events[0]["data"]["turnRef"].is_object());
    }
    assert!(fake.cancel_count(1) + fake.cancel_count(2) >= 1);
}

#[tokio::test]
async fn non_streaming_done_and_child_error_carry_turn_ref_and_dispatch_evidence() {
    let fake = FakeState::new(Arc::new(normal_behavior));
    let (app, bridge) = app_with_fake(IdentityMode::Strict, &fake);
    let response = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/ask",
            Some(r#"{"text":"bitte stream","stream":false,"requestId":"non-stream"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let value: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(value["type"], "assistant.done");
    assert_eq!(value["data"]["text"], "ok");
    assert_eq!(value["data"]["turnRef"]["gatewayInstanceId"], bridge.gateway_instance_id());
    assert_instance_id(&value["data"]["turnRef"]["jarvisInstanceId"]);
    assert_eq!(value["data"]["turnRef"]["askSeq"], 1);

    let fake_error = FakeState::new(Arc::new(|request: &Value| {
        if request["op"] == "ask" {
            vec![json!({"event": "error", "data": {"code": "privacy_denied", "message": "nein"}})]
        } else {
            normal_behavior(request)
        }
    }));
    let (app_error, bridge_error) = app_with_fake(IdentityMode::Strict, &fake_error);
    let response = app_error
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/ask",
            Some(r#"{"text":"privacy","stream":false,"requestId":"non-stream-error"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let value: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(value["data"]["code"], "privacy_denied");
    assert_eq!(value["data"]["dispatched"], true);
    assert_eq!(value["data"]["dispatchEvidence"], "unknown");
    assert_ne!(value["data"]["dispatchEvidence"], "rejected_by_child");
    assert_eq!(
        value["data"]["turnRef"]["gatewayInstanceId"],
        bridge_error.gateway_instance_id()
    );
    assert_instance_id(&value["data"]["turnRef"]["jarvisInstanceId"]);
}

#[tokio::test]
async fn concurrent_explicit_cancel_and_drop_write_at_most_once() {
    let fake = FakeState::new(Arc::new(|request: &Value| {
        if request["op"] == "ask" {
            Vec::new()
        } else {
            normal_behavior(request)
        }
    }));
    let (_app, bridge) = app_with_fake(IdentityMode::Strict, &fake);
    let ask = bridge.ask("concurrent", false).unwrap();
    let turn = ask.id;
    assert!(fake.wait_writes(1, Duration::from_secs(2)));
    let gateway_id = bridge.gateway_instance_id().to_string();
    let child_id = bridge.current_jarvis_instance_id().unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let bridge_for_cancel = bridge.clone();
    let barrier_for_cancel = barrier.clone();
    let gateway_for_cancel = gateway_id.clone();
    let child_for_cancel = child_id.clone();
    let cancel_thread = thread::spawn(move || {
        barrier_for_cancel.wait();
        bridge_for_cancel
            .cancel_controlled(
                turn,
                Some(&gateway_for_cancel),
                Some(&child_for_cancel),
                true,
                Duration::from_secs(2),
            )
            .unwrap()
    });
    barrier.wait();
    drop(ask);
    let report = cancel_thread.join().unwrap();
    assert!(wait_until(
        || bridge.cleanup_status()["pending"] == 0
            && bridge.cleanup_status()["total"].as_u64().unwrap() >= 2,
        Duration::from_secs(2)
    ));
    assert_eq!(fake.cancel_count(turn), 1);
    assert!(
        matches!(
            report.outcome.as_str(),
            "written" | "dedup_skipped" | "ack_timeout"
        ),
        "unexpected explicit outcome {:?}",
        report.outcome
    );
}

#[tokio::test]
async fn sse_client_disconnect_submits_exactly_one_cleanup() {
    let fake = FakeState::new(Arc::new(|request: &Value| {
        if request["op"] == "ask" {
            Vec::new()
        } else {
            normal_behavior(request)
        }
    }));
    let (app, bridge) = app_with_fake(IdentityMode::Strict, &fake);
    let response = app
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/ask",
            Some(r#"{"text":"disconnect","requestId":"sse-drop"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(fake.wait_writes(1, Duration::from_secs(2)));
    let turn = fake.writes_snapshot()[0]["id"].as_u64().unwrap() as u32;
    drop(response);
    assert!(wait_until(
        || fake.cancel_count(turn) == 1 && bridge.cleanup_status()["pending"] == 0,
        Duration::from_secs(2)
    ));
    assert_eq!(fake.cancel_count(turn), 1);
}

#[test]
fn jarvis_event_metadata_is_available_for_gateway() {
    // Compile-time usage guard for the public event type fields.
    let _ = |event: JarvisEvent| {
        let _ = event.jarvis_instance_id;
        let _ = event.dispatch_evidence;
        let _ = event.child_terminal;
        let _ = event.cleanup_required;
        let _ = event.uncertain;
    };
}
