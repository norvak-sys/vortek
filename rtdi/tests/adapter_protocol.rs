//! Contract tests for the loopback JSONL adapter protocol using a mock backend
//! and a local loopback test server. No desktop interaction, no cloud.

use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use rtdi_perception::action::{
    ActionKind, ActionPolicy, ActionRequest, ActionResult, BlockReason, CancelToken,
};
use rtdi_perception::adapter::{
    handle_request_line, AdapterBackend, AdapterConfig, AdapterServer, ReferenceCheck,
    SCHEMA_ADAPTER_ERROR, SCHEMA_ADAPTER_REPLY, SCHEMA_ADAPTER_REQUEST,
};
use rtdi_perception::context::{build_context, ContextPolicy, DesktopContext, MonitorInfo};
use rtdi_perception::contract::{
    ForegroundWindow, PerceptionPolicy, PerceptionSnapshot, Rect, UiElement, UiSummary,
    SCHEMA_SNAPSHOT,
};
use rtdi_perception::reference::UiRef;

const TOKEN: &str = "test-token-0123456789abcdef";

struct MockBackend {
    calls: AtomicU64,
}

impl MockBackend {
    fn new() -> Self {
        Self { calls: AtomicU64::new(0) }
    }
}

fn mock_context(seq: u64, budget: u32) -> DesktopContext {
    let monitor = MonitorInfo {
        device: r"\\.\DISPLAY1".into(),
        bounds: Rect { left: 0, top: 0, right: 2560, bottom: 1440 },
        work_area: Rect { left: 0, top: 0, right: 2560, bottom: 1400 },
        dpi: 96,
        scale_percent: 100,
        primary: true,
    };
    let window = ForegroundWindow {
        hwnd: 500,
        title: "Mock App".into(),
        class_name: Some("MockClass".into()),
        pid: 99,
        process_name: Some("mock.exe".into()),
        bounds: Some(Rect { left: 10, top: 10, right: 1010, bottom: 710 }),
        visible: true,
    };
    let elements = vec![
        UiElement {
            index: 0,
            depth: 0,
            control_type: 50032,
            role: "Window".into(),
            name: "Mock App".into(),
            automation_id: None,
            class_name: None,
            bounds: window.bounds,
            enabled: true,
            offscreen: false,
            is_password: false,
            runtime_id: Some(vec![42, 500]),
            has_focus: false,
        },
        UiElement {
            index: 1,
            depth: 1,
            control_type: 50000,
            role: "Button".into(),
            name: "Aktion ausführen".into(),
            automation_id: Some("101".into()),
            class_name: None,
            bounds: Some(Rect { left: 20, top: 20, right: 220, bottom: 56 }),
            enabled: true,
            offscreen: false,
            is_password: false,
            runtime_id: Some(vec![42, 501]),
            has_focus: false,
        },
    ];
    let mut snapshot = PerceptionSnapshot {
        schema: SCHEMA_SNAPSHOT.into(),
        seq,
        captured_at_unix_ms: 100_000,
        trigger: "adapter".into(),
        phase: "semantic".into(),
        elapsed_ms: 1,
        policy: PerceptionPolicy::default(),
        foreground: Some(window),
        ui: UiSummary { element_count: elements.len() as u32, max_depth_reached: 1, truncated: false, password_elements: 0 },
        elements,
        capture: None,
        semantic_digest: String::new(),
        warnings: Vec::new(),
        ready_for_vision: true,
    };
    snapshot.refresh_digest();
    build_context(
        &snapshot,
        vec![monitor.clone()],
        Some(monitor),
        &ContextPolicy { budget_elements: budget, stale_after_ms: 3000, local_only: true },
        100_010,
        None,
    )
}

impl AdapterBackend for MockBackend {
    fn context(
        &self,
        _hwnd: Option<u64>,
        budget_elements: u32,
        _stale_after_ms: u64,
        seq: u64,
    ) -> Result<DesktopContext, String> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(mock_context(seq, budget_elements))
    }

    fn resolve(&self, reference: &UiRef) -> Result<ReferenceCheck, String> {
        if reference.window_hwnd == 0 {
            return Ok(ReferenceCheck::invalid("window_gone"));
        }
        if reference.name == "Aktion ausführen" && reference.runtime_id == Some(vec![42, 501]) {
            return Ok(ReferenceCheck::valid());
        }
        if reference.name == "Aktion ausführen" {
            return Ok(ReferenceCheck::invalid("element_changed"));
        }
        Ok(ReferenceCheck::invalid("element_gone"))
    }

    fn action(
        &self,
        request: &ActionRequest,
        _policy: &ActionPolicy,
        _cancel: &CancelToken,
    ) -> ActionResult {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        ActionResult {
            schema: "vortek.rtdi.action-result.v1".into(),
            request_id: request.request_id.clone(),
            action: request.action,
            status: "dry_run".into(),
            dry_run: true,
            confirmed: request.confirmed,
            block_reason: None,
            target: Some(request.target.clone()),
            window_title: None,
            pre_digest: None,
            post_digest: None,
            detail: Some("mock backend".into()),
            verification: rtdi_perception::action::Verification::not_attempted("mock"),
            elapsed_ms: 0,
            user_priority: false,
            captured_at_unix_ms: 1,
        }
    }
}

fn request(id: &str, token: &str, method: &str, params: serde_json::Value) -> String {
    serde_json::json!({
        "schema": SCHEMA_ADAPTER_REQUEST,
        "id": id,
        "token": token,
        "method": method,
        "params": params,
    })
    .to_string()
}

fn parse_reply(line: &str) -> serde_json::Value {
    serde_json::from_str(line).expect("reply must be JSON")
}

fn mock_action_request() -> serde_json::Value {
    let ctx = mock_context(1, 8);
    let target: UiRef = ctx.selected.iter().find(|c| c.reference.name == "Aktion ausführen").unwrap().reference.clone();
    serde_json::to_value(ActionRequest::new(target, ActionKind::Invoke, None, false, true)).unwrap()
}

#[test]
fn config_fails_closed_for_weak_token_and_non_loopback_bind() {
    let valid_policy = {
        let mut p = ActionPolicy::default();
        p.allowed_processes = vec!["mock.exe".into()];
        p
    };
    let short = AdapterConfig::new("short", false, ActionPolicy::default());
    assert!(short.validate().is_err());

    let actions_without_allowlist = AdapterConfig::new(TOKEN, true, ActionPolicy::default());
    assert!(actions_without_allowlist.validate().is_err());

    let config = AdapterConfig::new(TOKEN, true, valid_policy.clone());
    let non_loopback: SocketAddr = "0.0.0.0:0".parse().unwrap();
    let err = AdapterServer::bind(non_loopback, config.clone(), Box::new(MockBackend::new()));
    assert!(err.is_err(), "non-loopback bind must be rejected");

    let bad_limit = AdapterConfig { max_line_bytes: 64, ..config.clone() };
    assert!(bad_limit.validate().is_err());
    let zero_requests = AdapterConfig { max_requests_per_connection: 0, ..config };
    assert!(zero_requests.validate().is_err());
}

#[test]
fn request_contract_rejects_bad_input_and_keeps_read_only_default() {
    let config = AdapterConfig::new(TOKEN, false, ActionPolicy::default());
    let backend = MockBackend::new();
    let seq = AtomicU64::new(0);

    let call = |line: &str| handle_request_line(line, &config, &backend, &seq);

    // Ping works with a valid token and matching id.
    let (reply, close) = call(&request("p1", TOKEN, "ping", serde_json::json!({})));
    let value = parse_reply(&reply);
    assert_eq!(value["schema"], SCHEMA_ADAPTER_REPLY);
    assert_eq!(value["id"], "p1");
    assert_eq!(value["ok"], true);
    assert_eq!(value["result"]["pong"], true);
    assert!(!close);

    // Invalid JSON.
    let (reply, close) = call("{not json");
    let value = parse_reply(&reply);
    assert_eq!(value["schema"], SCHEMA_ADAPTER_ERROR);
    assert_eq!(value["error"], "invalid_json");
    assert!(!close);

    // Wrong schema.
    let bad_schema = serde_json::json!({"schema": "other.v1", "id": "x", "token": TOKEN, "method": "ping"});
    let (reply, _) = call(&bad_schema.to_string());
    assert_eq!(parse_reply(&reply)["error"], "invalid_schema");

    // Missing or wrong token is unauthorized and closes the connection.
    let (reply, close) = call(&request("u1", "wrong-token-0123456789", "ping", serde_json::json!({})));
    let value = parse_reply(&reply);
    assert_eq!(value["error"], "unauthorized");
    assert_eq!(value["id"], "u1");
    assert!(close);

    // Missing id.
    let no_id = serde_json::json!({"schema": SCHEMA_ADAPTER_REQUEST, "token": TOKEN, "method": "ping"});
    let (reply, _) = call(&no_id.to_string());
    assert_eq!(parse_reply(&reply)["error"], "invalid_id");

    // Context: valid reply with schema, local_only and requested budget.
    let (reply, _) = call(&request("c1", TOKEN, "context", serde_json::json!({"budget": 6, "stale_ms": 2000})));
    let value = parse_reply(&reply);
    assert_eq!(value["ok"], true);
    let ctx: DesktopContext = serde_json::from_value(value["result"].clone()).unwrap();
    assert!(ctx.validate().is_ok());
    assert_eq!(ctx.policy.budget_elements, 6);
    assert!(ctx.policy.local_only);
    assert!(ctx.selected.len() <= 6);
    assert_eq!(ctx.seq, 1);

    // Invalid budgets and stale values.
    let (reply, _) = call(&request("c2", TOKEN, "context", serde_json::json!({"budget": 0})));
    assert_eq!(parse_reply(&reply)["error"], "invalid_params");
    let (reply, _) = call(&request("c3", TOKEN, "context", serde_json::json!({"budget": 65})));
    assert_eq!(parse_reply(&reply)["error"], "invalid_params");
    let (reply, _) = call(&request("c4", TOKEN, "context", serde_json::json!({"stale_ms": 50})));
    assert_eq!(parse_reply(&reply)["error"], "invalid_params");

    // Ask: local-only adapter response within byte budget.
    let (reply, _) = call(&request(
        "a1",
        TOKEN,
        "ask",
        serde_json::json!({"question": "Welches Programm ist aktiv?", "budget_bytes": 600}),
    ));
    let value = parse_reply(&reply);
    assert_eq!(value["ok"], true);
    assert_eq!(value["result"]["schema"], "vortek.rtdi.adapter-response.v1");
    assert_eq!(value["result"]["cloud_used"], false);
    assert_eq!(value["result"]["answered"], true);
    assert_eq!(value["result"]["packet"]["cloud_allowed"], false);
    assert!(value["result"]["packet"]["bytes_used"].as_u64().unwrap() <= 600);
    assert!(value["result"]["answer"].as_str().unwrap().contains("mock.exe"));

    let (reply, _) = call(&request("a2", TOKEN, "ask", serde_json::json!({"question": ""})));
    assert_eq!(parse_reply(&reply)["error"], "invalid_params");
    let (reply, _) = call(&request("a3", TOKEN, "ask", serde_json::json!({"question": "x", "budget_bytes": 10})));
    assert_eq!(parse_reply(&reply)["error"], "invalid_params");

    // Actions are disabled by default: a valid action request returns a blocked result.
    let (reply, _) = call(&request(
        "x1",
        TOKEN,
        "act",
        serde_json::json!({"action_request": mock_action_request()}),
    ));
    let value = parse_reply(&reply);
    assert_eq!(value["ok"], true);
    assert_eq!(value["result"]["schema"], "vortek.rtdi.action-result.v1");
    assert_eq!(value["result"]["status"], "blocked");
    assert_eq!(value["result"]["block_reason"], "action_not_allowed");

    let (reply, _) = call(&request("x2", TOKEN, "act", serde_json::json!({})));
    assert_eq!(parse_reply(&reply)["error"], "invalid_params");

    // Reference resolution: valid target, changed target and missing ui_ref.
    let ctx = mock_context(1, 8);
    let valid_ref = ctx
        .selected
        .iter()
        .find(|c| c.reference.name == "Aktion ausführen")
        .unwrap()
        .reference
        .clone();
    let (reply, _) = call(&request("r1", TOKEN, "resolve", serde_json::json!({"ui_ref": valid_ref})));
    let value = parse_reply(&reply);
    assert_eq!(value["ok"], true, "resolve reply: {value}");
    assert_eq!(value["result"]["schema"], "vortek.rtdi.reference-check.v1");
    assert_eq!(value["result"]["valid"], true);

    let mut changed_ref = valid_ref.clone();
    changed_ref.runtime_id = Some(vec![42, 999]);
    let (reply, _) = call(&request("r2", TOKEN, "resolve", serde_json::json!({"ui_ref": changed_ref})));
    let value = parse_reply(&reply);
    assert_eq!(value["result"]["valid"], false);
    assert_eq!(value["result"]["reason"], "element_changed");

    let (reply, _) = call(&request("r3", TOKEN, "resolve", serde_json::json!({})));
    assert_eq!(parse_reply(&reply)["error"], "invalid_params");

    // Unknown method.
    let (reply, _) = call(&request("m1", TOKEN, "exec_shell", serde_json::json!({})));
    assert_eq!(parse_reply(&reply)["error"], "unsupported_method");

    // Oversized line is rejected and closes the connection.
    let huge = "x".repeat(config.max_line_bytes + 1);
    let (reply, close) = call(&huge);
    assert_eq!(parse_reply(&reply)["error"], "line_too_large");
    assert!(close);

    // Backend was used for context/ask only (act is refused before the backend;
    // resolve does not increment the context/action call counter).
    assert_eq!(backend.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[test]
fn loopback_test_server_roundtrip_and_line_limit() {
    let mut policy = ActionPolicy::default();
    policy.allowed_processes = vec!["mock.exe".into()];
    let config = AdapterConfig {
        max_line_bytes: 512,
        ..AdapterConfig::new(TOKEN, true, policy)
    };
    let server = AdapterServer::bind(
        "127.0.0.1:0".parse().unwrap(),
        config,
        Box::new(MockBackend::new()),
    )
    .expect("bind loopback");
    let addr = server.local_addr().unwrap();
    assert!(addr.ip().is_loopback());
    let handle = std::thread::spawn(move || server.serve(Some(1)));

    let stream = TcpStream::connect(addr).expect("connect loopback");
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);

    let mut send = |line: &str| -> serde_json::Value {
        writer.write_all(line.as_bytes()).unwrap();
        writer.write_all(b"\n").unwrap();
        writer.flush().unwrap();
        let mut reply = String::new();
        reader.read_line(&mut reply).unwrap();
        parse_reply(reply.trim())
    };

    // Ping.
    let value = send(&request("r1", TOKEN, "ping", serde_json::json!({})));
    assert_eq!(value["ok"], true);
    assert_eq!(value["id"], "r1");

    // Action request reaches the mock backend only because enable_actions is true.
    let value = send(&request("r2", TOKEN, "act", serde_json::json!({"action_request": mock_action_request()})));
    assert_eq!(value["result"]["status"], "dry_run");

    // Too-long line: server answers with an error and closes the connection.
    let huge = "y".repeat(600);
    let value = send(&huge);
    assert_eq!(value["error"], "line_too_large");
    drop(reader);
    drop(writer);

    let handled = handle.join().unwrap().expect("server join");
    assert_eq!(handled, 1);
}

#[test]
fn mock_action_request_parses_as_contract() {
    let value = mock_action_request();
    let parsed: ActionRequest = serde_json::from_value(value).unwrap();
    assert_eq!(parsed.action, ActionKind::Invoke);
    assert_eq!(parsed.schema, "vortek.rtdi.action-request.v1");
    assert_eq!(parsed.target.process_name.as_deref(), Some("mock.exe"));
    assert_ne!(parsed.request_id.len(), 0);
    let _ = BlockReason::ActionNotAllowed;
}
