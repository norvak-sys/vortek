//! CA07-G1-B-HF01 deterministic regression tests for the G1-BR findings.

use std::{
    io,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::{self, Sender},
        Arc, Condvar, Mutex,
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
    jarvis::{IdentityMode, JarvisBridge, JarvisChild, JarvisConfig},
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
    panic_write: AtomicBool,
}

impl FakeState {
    fn new(behavior: Behavior) -> Arc<Self> {
        Arc::new(Self {
            spawns: AtomicU32::new(0),
            writes: Mutex::new(Vec::new()),
            cv: Condvar::new(),
            lines_tx: Mutex::new(None),
            behavior: Mutex::new(behavior),
            panic_write: AtomicBool::new(false),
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

    fn send_line(&self, line: &str) {
        if let Some(tx) = self.lines_tx.lock().unwrap().clone() {
            let _ = tx.send(line.to_string());
        }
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
        if self.fake.panic_write.load(Ordering::SeqCst) {
            panic!("injected manager write panic");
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
            json!({"event": "start", "data": {"kind": "local_chat"}}),
            json!({"event": "delta", "data": {"text": "ok"}}),
            json!({"event": "done", "data": {"kind": "local_chat"}}),
        ],
        "cancel" => vec![json!({"event": "done", "data": {"connected": true, "active": null}})],
        "preview" => vec![json!({"event": "done", "data": {"text": "vorschau", "kind": "preview"}})],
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
async fn f01_active_turn_keeps_status_probe_and_second_ask_responsive() {
    let fake = FakeState::new(Arc::new(|request: &Value| {
        if request["op"] == "ask" && request["text"] == "active" {
            Vec::new()
        } else {
            normal_behavior(request)
        }
    }));
    let (app, bridge) = app_with_fake(IdentityMode::Strict, &fake);
    let resp_a = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/ask",
            Some(r#"{"text":"active","requestId":"active-a"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(resp_a.status(), StatusCode::OK);
    assert!(fake.wait_writes(1, Duration::from_secs(2)));
    let turn_a = fake.writes_snapshot()[0]["id"].as_u64().unwrap() as u32;

    let probe = tokio::time::timeout(
        Duration::from_millis(1500),
        app.clone()
            .oneshot(request(Method::GET, "/v1/jarvis/status?probe=1", None)),
    )
    .await
    .expect("status probe must stay responsive during active turn")
    .unwrap();
    assert_eq!(probe.status(), StatusCode::OK);
    let probe: Value = serde_json::from_str(&text(probe).await).unwrap();
    assert_eq!(probe["data"]["connection"], "connected");
    let probed_child = assert_instance_id(&probe["data"]["jarvisInstanceId"]);
    assert_eq!(
        bridge.current_jarvis_instance_id().as_deref(),
        Some(probed_child.as_str())
    );
    assert_eq!(fake.spawns.load(Ordering::SeqCst), 1);

    let resp_b = tokio::time::timeout(
        Duration::from_millis(1500),
        app.clone().oneshot(request(
            Method::POST,
            "/v1/jarvis/ask",
            Some(r#"{"text":"second","requestId":"active-b"}"#),
        )),
    )
    .await
    .expect("second ask must be admitted during active turn")
    .unwrap();
    assert_eq!(resp_b.status(), StatusCode::OK);
    let body_b = tokio::time::timeout(Duration::from_millis(1500), text(resp_b))
        .await
        .expect("second ask must complete while first turn stays active");
    let events_b = parse_sse(&body_b);
    assert!(events_b.iter().any(|event| event["type"] == "assistant.done"));
    let done_b = events_b
        .iter()
        .find(|event| event["type"] == "assistant.done")
        .unwrap();
    assert_eq!(done_b["data"]["turnRef"]["jarvisInstanceId"], probed_child);
    let turn_b = done_b["data"]["turnRef"]["turn"].as_u64().unwrap() as u32;
    assert_ne!(turn_b, turn_a);
    assert_eq!(fake.spawns.load(Ordering::SeqCst), 1);
    assert_eq!(fake.cancel_count(turn_a), 0);

    drop(resp_a);
    assert!(wait_until(
        || fake.cancel_count(turn_a) == 1,
        Duration::from_secs(2)
    ));
}

#[tokio::test]
async fn f01_delayed_probe_is_uncertain_and_never_reports_idle() {
    let fake = FakeState::new(Arc::new(|request: &Value| match request["op"].as_str() {
        Some("ask") if request["text"] == "keep" => Vec::new(),
        Some("status") => Vec::new(),
        _ => normal_behavior(request),
    }));
    let (app, bridge) = app_with_fake(IdentityMode::Strict, &fake);
    let keep = bridge.ask("keep", false).unwrap();
    assert!(fake.wait_writes(1, Duration::from_secs(2)));
    let turn = keep.id;

    let probe = tokio::time::timeout(
        Duration::from_secs(6),
        app.clone()
            .oneshot(request(Method::GET, "/v1/jarvis/status?probe=1", None)),
    )
    .await
    .expect("probe must finish after the handler timeout")
    .unwrap();
    assert_eq!(probe.status(), StatusCode::OK);
    let probe: Value = serde_json::from_str(&text(probe).await).unwrap();
    assert_ne!(
        probe["data"]["connection"], "idle",
        "delayed probe must not be reported as confirmed idle"
    );
    assert_eq!(probe["data"]["connection"], "uncertain");
    assert!(probe["data"]["jarvisInstanceId"].is_null());
    assert!(probe["data"]["active"].is_null());
    assert_eq!(fake.spawns.load(Ordering::SeqCst), 1);

    drop(keep);
    assert!(wait_until(
        || fake.cancel_count(turn) == 1,
        Duration::from_secs(2)
    ));
}

#[tokio::test]
async fn f03_early_drop_and_invalidation_retire_turns_without_leak() {
    let fake = FakeState::new(Arc::new(|request: &Value| {
        if request["op"] == "ask" {
            let text = request["text"].as_str().unwrap_or("");
            if text.starts_with("drop-") {
                vec![json!({"event": "start", "data": {}})]
            } else if text.starts_with("bad-") {
                vec![json!({"raw": "{broken json"})]
            } else {
                normal_behavior(request)
            }
        } else {
            normal_behavior(request)
        }
    }));
    let (app, bridge) = app_with_fake(IdentityMode::Strict, &fake);
    assert_eq!(app.clone().oneshot(request(Method::GET, "/health", None)).await.unwrap().status(), StatusCode::OK);
    let _app = app;

    for index in 0..66u32 {
        let ask = bridge.ask(&format!("drop-{index}"), false).unwrap();
        let turn = ask.id;
        assert!(wait_until(
            || fake
                .writes_snapshot()
                .iter()
                .any(|item| item["op"] == "ask" && item["id"] == turn),
            Duration::from_secs(2)
        ));
        drop(ask);
        // First non-terminal event hits the dropped subscriber and removes it;
        // the later terminal event must still retire the turn record.
        fake.send_line(&json!({"id": turn, "event": "delta", "data": {"text": "late"}}).to_string());
        fake.send_line(&json!({"id": turn, "event": "done", "data": {}}).to_string());
    }
    assert!(wait_until(
        || bridge.cleanup_status()["activeTurns"] == 0
            && bridge.cleanup_status()["pending"] == 0,
        Duration::from_secs(5)
    ), "dropped turns leaked activeTurns={} pending={}", bridge.cleanup_status()["activeTurns"], bridge.cleanup_status()["pending"]);

    for index in 0..66u32 {
        let ask = bridge.ask(&format!("bad-{index}"), false).unwrap();
        let turn = ask.id;
        assert!(wait_until(
            || fake
                .writes_snapshot()
                .iter()
                .any(|item| item["op"] == "ask" && item["id"] == turn),
            Duration::from_secs(2)
        ));
        // Malformed line drains subscribers; a later child terminal must still
        // retire the turn record and must not resurrect anything.
        fake.send_line(&json!({"id": turn, "event": "done", "data": {}}).to_string());
        drop(ask);
    }
    // Late event for a retired/unknown turn must have no effect.
    fake.send_line(&json!({"id": 999_999u32, "event": "done", "data": {}}).to_string());
    assert!(wait_until(
        || bridge.cleanup_status()["activeTurns"] == 0
            && bridge.cleanup_status()["pending"] == 0,
        Duration::from_secs(5)
    ));
    let status = bridge.cleanup_status();
    assert_eq!(status["activeTurns"], 0);
    assert_eq!(status["pending"], 0);
    assert_eq!(status["overflow"], false);
    assert!(status["discardedChildEvents"].as_u64().unwrap() >= 66);
    assert_eq!(status["unconfirmed"], true);
    assert_eq!(fake.spawns.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn f07_legacy_both_ids_validate_jarvis_and_strict_validation_precedes_dedup() {
    let fake = FakeState::new(Arc::new(|request: &Value| {
        if request["op"] == "ask" {
            Vec::new()
        } else {
            normal_behavior(request)
        }
    }));
    let (app, bridge) = app_with_fake(IdentityMode::Legacy, &fake);
    let ask = bridge.ask("legacy-keep", false).unwrap();
    let turn = ask.id;
    assert!(fake.wait_writes(1, Duration::from_secs(2)));
    let gateway_id = bridge.gateway_instance_id().to_string();
    let child_id = bridge.current_jarvis_instance_id().unwrap();
    let mut wrong_jarvis = "f".repeat(32);
    if wrong_jarvis == child_id {
        wrong_jarvis = "e".repeat(32);
    }
    let writes_before = fake.writes_snapshot().len();
    let response = app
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
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(body["data"]["code"], "identity_mismatch");
    assert_eq!(fake.writes_snapshot().len(), writes_before);
    assert_eq!(fake.spawns.load(Ordering::SeqCst), 1);
    drop(ask);

    // Legacy both-ID cancel without any child must not create a manager/child.
    let fake_empty = FakeState::new(Arc::new(normal_behavior));
    let (app_empty, bridge_empty) = app_with_fake(IdentityMode::Legacy, &fake_empty);
    let response = app_empty
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/cancel",
            Some(&json!({
                "target": 1,
                "gatewayInstanceId": bridge_empty.gateway_instance_id(),
                "jarvisInstanceId": "a".repeat(32)
            })
            .to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(body["data"]["code"], "identity_mismatch");
    assert_eq!(fake_empty.spawns.load(Ordering::SeqCst), 0);
    assert!(fake_empty.writes_snapshot().is_empty());

    // Strict: identity validation precedes lifecycle dedup.
    let fake_strict = FakeState::new(Arc::new(|request: &Value| {
        if request["op"] == "ask" {
            Vec::new()
        } else {
            normal_behavior(request)
        }
    }));
    let (app_strict, bridge_strict) = app_with_fake(IdentityMode::Strict, &fake_strict);
    let strict_ask = bridge_strict.ask("strict-keep", false).unwrap();
    let strict_turn = strict_ask.id;
    assert!(fake_strict.wait_writes(1, Duration::from_secs(2)));
    let gw = bridge_strict.gateway_instance_id().to_string();
    let child = bridge_strict.current_jarvis_instance_id().unwrap();
    let first = app_strict
        .clone()
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/cancel",
            Some(&json!({"target": strict_turn, "gatewayInstanceId": gw, "jarvisInstanceId": child}).to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let first_body: Value = serde_json::from_str(&text(first).await).unwrap();
    assert_eq!(first_body["data"]["cleanup"]["outcome"], "written");
    assert!(fake_strict.wait_writes(2, Duration::from_secs(2)));
    let second = app_strict
        .clone()
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/cancel",
            Some(&json!({"target": strict_turn, "gatewayInstanceId": gw, "jarvisInstanceId": child}).to_string()),
        ))
        .await
        .unwrap();
    let second_body: Value = serde_json::from_str(&text(second).await).unwrap();
    assert_eq!(second_body["data"]["cleanup"]["outcome"], "dedup_skipped");
    let mut wrong_child = "f".repeat(32);
    if wrong_child == child {
        wrong_child = "e".repeat(32);
    }
    let third = app_strict
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/cancel",
            Some(&json!({"target": strict_turn, "gatewayInstanceId": gw, "jarvisInstanceId": wrong_child}).to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(third.status(), StatusCode::CONFLICT);
    let third_body: Value = serde_json::from_str(&text(third).await).unwrap();
    assert_eq!(third_body["data"]["code"], "identity_mismatch");
    assert_eq!(fake_strict.cancel_count(strict_turn), 1);
    drop(strict_ask);
}

/// Serialises changes of the process-global `FERRUM_BRAIN_LAB` and restores the
/// previous value even when an assertion panics.
struct BrainLabGuard {
    previous: Option<std::ffi::OsString>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl BrainLabGuard {
    fn unset() -> Self {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let lock = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os("FERRUM_BRAIN_LAB");
        std::env::remove_var("FERRUM_BRAIN_LAB");
        Self {
            previous,
            _lock: lock,
        }
    }
}

impl Drop for BrainLabGuard {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(value) => std::env::set_var("FERRUM_BRAIN_LAB", value),
            None => std::env::remove_var("FERRUM_BRAIN_LAB"),
        }
    }
}

#[tokio::test]
async fn f09_smalltalk_and_preview_are_explicit_non_inference_responses() {
    let _lab = BrainLabGuard::unset();
    let fake = FakeState::new(Arc::new(normal_behavior));
    let (app, bridge) = app_with_fake(IdentityMode::Strict, &fake);
    let gateway_id = bridge.gateway_instance_id().to_string();

    let non_stream = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/ask",
            Some(r#"{"text":"Hey Jarvis, wie geht es dir?","stream":false,"requestId":"small-1"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(non_stream.status(), StatusCode::OK);
    let body: Value = serde_json::from_str(&text(non_stream).await).unwrap();
    let data = &body["data"];
    assert_eq!(data["turnKind"], "deterministic_smalltalk");
    assert_eq!(data["inference"], false);
    assert_eq!(data["askTurn"], false);
    assert_eq!(data["dispatched"], false);
    assert_eq!(data["dispatchEvidence"], "not_sent");
    assert!(data["turnRef"].is_null());
    assert_eq!(data["gatewayInstanceId"], gateway_id);
    assert_eq!(data["identityMode"], "strict");
    assert_eq!(data["asksStarted"], 0);
    assert!(data["jarvisInstanceId"].is_null());
    assert_eq!(bridge.asks_started(), 0);

    let stream = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/ask",
            Some(r#"{"text":"Hey Jarvis, wie geht es dir?","requestId":"small-2"}"#),
        ))
        .await
        .unwrap();
    let events = parse_sse(&text(stream).await);
    assert!(events.len() >= 2);
    for event in &events {
        assert_eq!(event["data"]["turnKind"], "deterministic_smalltalk");
        assert_eq!(event["data"]["inference"], false);
        assert_eq!(event["data"]["askTurn"], false);
        assert_eq!(event["data"]["dispatched"], false);
        assert_eq!(event["data"]["dispatchEvidence"], "not_sent");
        assert!(event["data"]["turnRef"].is_null());
        assert_eq!(event["data"]["gatewayInstanceId"], gateway_id);
        assert_eq!(event["data"]["asksStarted"], 0);
    }
    assert_eq!(fake.spawns.load(Ordering::SeqCst), 0);
    assert_eq!(bridge.asks_started(), 0);

    std::env::set_var("FERRUM_BRAIN_LAB", "3"); // restored by `_lab`, also on panic
    let preview = app
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/ask",
            Some(r#"{"text":"Vorschau","preview":true,"requestId":"preview-1"}"#),
        ))
        .await
        .unwrap();
    std::env::remove_var("FERRUM_BRAIN_LAB");
    assert_eq!(preview.status(), StatusCode::OK);
    let body: Value = serde_json::from_str(&text(preview).await).unwrap();
    let data = &body["data"];
    assert_eq!(data["turnKind"], "preview");
    assert_eq!(data["askTurn"], false);
    assert_eq!(data["inference"], false);
    assert_eq!(data["dispatched"], false);
    assert_eq!(data["dispatchEvidence"], "not_sent");
    assert!(data["turnRef"].is_null());
    assert_eq!(data["gatewayInstanceId"], gateway_id);
    assert_eq!(data["identityMode"], "strict");
    assert_instance_id(&data["jarvisInstanceId"]);
    assert_eq!(bridge.asks_started(), 0);
}

#[tokio::test]
async fn f10_strict_cancel_without_manager_is_unconfirmed_and_recorded() {
    let fake = FakeState::new(Arc::new(normal_behavior));
    let (app, bridge) = app_with_fake(IdentityMode::Strict, &fake);
    let gateway_id = bridge.gateway_instance_id().to_string();
    let jarvis_id = "a".repeat(32);
    let report = bridge
        .cancel_controlled(2, Some(&gateway_id), Some(&jarvis_id), true, Duration::from_millis(250))
        .unwrap();
    assert_eq!(report.outcome.as_str(), "skipped_child_absent");
    assert!(report.unconfirmed);
    let status = bridge.cleanup_status();
    assert_eq!(status["total"], 1);
    assert_eq!(status["pending"], 0);
    assert_eq!(status["unconfirmed"], true);
    assert_eq!(status["recent"][0]["reason"], "skipped_child_absent");
    assert_eq!(fake.spawns.load(Ordering::SeqCst), 0);

    let response = app
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/cancel",
            Some(&json!({"target": 3, "gatewayInstanceId": gateway_id, "jarvisInstanceId": jarvis_id}).to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(body["data"]["code"], "identity_mismatch");
    assert_eq!(body["data"]["cleanup"]["outcome"], "skipped_child_absent");
    assert_eq!(body["data"]["cleanup"]["unconfirmed"], true);
    assert!(body["data"]["jarvisInstanceId"].is_null());
    assert_eq!(fake.spawns.load(Ordering::SeqCst), 0);
    assert_eq!(bridge.cleanup_status()["total"], 2);
}

#[tokio::test]
async fn f12_not_dispatched_and_terminal_outcomes_are_not_false_unconfirmed() {
    // Part A: ask dropped before a not-sent spawn result.
    let bridge_not_sent = JarvisBridge::with_spawner(
        config(IdentityMode::Strict).jarvis.clone(),
        Arc::new(|| Err("JARVIS-Binary nicht gefunden".to_string())),
    );
    let ask = bridge_not_sent.ask("not-sent", false).unwrap();
    drop(ask);
    assert!(wait_until(
        || bridge_not_sent.cleanup_status()["total"].as_u64().unwrap_or(0) >= 1
            && bridge_not_sent.cleanup_status()["pending"] == 0,
        Duration::from_secs(2)
    ));
    let status = bridge_not_sent.cleanup_status();
    assert_eq!(status["unconfirmed"], false);
    assert_eq!(status["recent"][0]["reason"], "not_dispatched");

    // Part B/C: terminal handled before the stream decodes it.
    let fake = FakeState::new(Arc::new(normal_behavior));
    let (_app, bridge) = app_with_fake(IdentityMode::Strict, &fake);
    let ask = bridge.ask("terminal-race", false).unwrap();
    let turn = ask.id;
    assert!(fake.wait_writes(1, Duration::from_secs(2)));
    assert!(wait_until(
        || bridge.cleanup_status()["activeTurns"] == 0,
        Duration::from_secs(2)
    ));
    drop(ask);
    assert!(wait_until(
        || bridge.cleanup_status()["total"].as_u64().unwrap_or(0) >= 1
            && bridge.cleanup_status()["pending"] == 0,
        Duration::from_secs(2)
    ));
    let status = bridge.cleanup_status();
    assert_eq!(status["unconfirmed"], false);
    assert_eq!(status["recent"][0]["reason"], "already_terminal");
    assert_eq!(fake.cancel_count(turn), 0);

    let gateway_id = bridge.gateway_instance_id().to_string();
    let child_id = bridge.current_jarvis_instance_id().unwrap();
    let report = bridge
        .cancel_controlled(
            turn,
            Some(&gateway_id),
            Some(&child_id),
            true,
            Duration::from_millis(500),
        )
        .unwrap();
    assert_eq!(report.outcome.as_str(), "already_terminal");
    assert!(!report.unconfirmed);
    assert_eq!(report.jarvis_instance_id.as_deref(), Some(child_id.as_str()));
    assert_eq!(fake.cancel_count(turn), 0);
    let status = bridge.cleanup_status();
    assert_eq!(status["unconfirmed"], false);
    assert_eq!(status["total"], 2);
}

#[tokio::test]
async fn f06_manager_panic_keeps_bound_child_identity_in_turn_ref() {
    let fake = FakeState::new(Arc::new(normal_behavior));
    let (app, bridge) = app_with_fake(IdentityMode::Strict, &fake);
    let mut warm = bridge.ask("warm", false).unwrap();
    while let Ok(Some(event)) = warm.next_event(Duration::from_secs(2)) {
        if event.event == "done" {
            break;
        }
    }
    drop(warm);
    let bound_child = bridge.current_jarvis_instance_id().unwrap();
    fake.panic_write.store(true, Ordering::SeqCst);
    let response = app
        .oneshot(request(
            Method::POST,
            "/v1/jarvis/ask",
            Some(r#"{"text":"panic","stream":false,"requestId":"panic-1"}"#),
        ))
        .await
        .unwrap();
    let body: Value = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(body["type"], "error");
    assert_eq!(body["data"]["dispatched"], true);
    assert_eq!(body["data"]["dispatchEvidence"], "unknown");
    assert_eq!(body["data"]["uncertain"], true);
    assert_eq!(body["data"]["turnRef"]["jarvisInstanceId"], bound_child);
    assert_eq!(
        body["data"]["turnRef"]["gatewayInstanceId"],
        bridge.gateway_instance_id()
    );
}

#[tokio::test]
async fn f13_jarvis_diagnostics_and_capabilities_carry_identity() {
    let fake = FakeState::new(Arc::new(normal_behavior));
    let (app, bridge) = app_with_fake(IdentityMode::Strict, &fake);
    let gateway_id = bridge.gateway_instance_id().to_string();
    let capabilities = app
        .clone()
        .oneshot(request(Method::GET, "/v1/jarvis/capabilities", None))
        .await
        .unwrap();
    assert_eq!(capabilities.status(), StatusCode::OK);
    let body: Value = serde_json::from_str(&text(capabilities).await).unwrap();
    assert_eq!(body["data"]["gatewayInstanceId"], gateway_id);
    assert_eq!(body["data"]["identityMode"], "strict");
    assert_eq!(body["data"]["asksStarted"], 0);
    let cap_child = assert_instance_id(&body["data"]["jarvisInstanceId"]);
    assert_eq!(
        bridge.current_jarvis_instance_id().as_deref(),
        Some(cap_child.as_str())
    );

    let diagnostics = app
        .oneshot(request(Method::GET, "/v1/jarvis/diagnostics", None))
        .await
        .unwrap();
    assert_eq!(diagnostics.status(), StatusCode::OK);
    let body: Value = serde_json::from_str(&text(diagnostics).await).unwrap();
    assert_eq!(body["data"]["gatewayInstanceId"], gateway_id);
    assert_eq!(body["data"]["jarvisInstanceId"], cap_child);
    assert_eq!(body["data"]["identityMode"], "strict");
    assert_eq!(body["data"]["asksStarted"], 0);
    assert_eq!(fake.spawns.load(Ordering::SeqCst), 1);
}
