//! Contract test against the real loopback JSONL adapter server (`rtdi-probe serve`)
//! with the controlled test application as the only action target.
//! The test process acts as the local cognitive-runtime client.

#![cfg(windows)]

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use rtdi_perception::action::{ActionKind, ActionRequest};
use rtdi_perception::context::DesktopContext;
use rtdi_perception::platform::{find_visible_windows_for_pid, init_dpi_awareness};

const TOKEN: &str = "rtdi-contract-token-0123456789";
const REQUEST_SCHEMA: &str = "vortek.rtdi.adapter-request.v1";

struct TestApp {
    child: Child,
    hwnd: u64,
}

impl TestApp {
    fn start() -> Self {
        init_dpi_awareness();
        let exe = env!("CARGO_BIN_EXE_rtdi-testapp");
        let child = Command::new(exe).spawn().expect("spawn rtdi-testapp");
        let pid = child.id();
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            if let Some(hwnd) = find_visible_windows_for_pid(pid).into_iter().next() {
                return Self { child, hwnd };
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("test app window did not appear");
    }
}

impl Drop for TestApp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Server {
    child: Child,
    _stdout: BufReader<ChildStdout>,
    addr: String,
}

impl Server {
    fn start(hwnd: u64, extra: &[&str]) -> Self {
        let exe = env!("CARGO_BIN_EXE_rtdi-probe");
        let mut command = Command::new(exe);
        command
            .args([
                "serve",
                "--port",
                "0",
                "--hwnd",
                &hwnd.to_string(),
                "--max-connections",
                "1",
            ])
            .args(extra)
            .env("RTDI_ADAPTER_TOKEN", TOKEN)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn rtdi-probe serve");
        let stdout = child.stdout.take().expect("server stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).expect("read listen line");
        let value: serde_json::Value =
            serde_json::from_str(line.trim()).unwrap_or_else(|_| panic!("listen line: {line:?}"));
        assert_eq!(value["schema"], "vortek.rtdi.adapter-listen.v1");
        assert_eq!(value["local_only"], true);
        let addr = value["addr"].as_str().expect("listen addr").to_string();
        assert!(addr.starts_with("127.0.0.1:"), "must listen on loopback: {addr}");
        Self { child, _stdout: reader, addr }
    }

    fn finish(mut self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Client {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
}

impl Client {
    fn connect(addr: &str) -> Self {
        let stream = TcpStream::connect(addr).expect("connect adapter loopback");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        Self {
            reader: BufReader::new(stream.try_clone().unwrap()),
            writer: stream,
        }
    }

    fn exchange(&mut self, line: &str) -> serde_json::Value {
        self.writer.write_all(line.as_bytes()).unwrap();
        self.writer.write_all(b"\n").unwrap();
        self.writer.flush().unwrap();
        let mut reply = String::new();
        self.reader.read_line(&mut reply).expect("read adapter reply");
        serde_json::from_str(reply.trim()).expect("adapter reply is JSON")
    }

    fn request(&mut self, id: &str, token: &str, method: &str, params: serde_json::Value) -> serde_json::Value {
        let line = serde_json::json!({
            "schema": REQUEST_SCHEMA,
            "id": id,
            "token": token,
            "method": method,
            "params": params,
        })
        .to_string();
        self.exchange(&line)
    }
}

#[test]
fn real_adapter_server_contract_with_testapp() {
    let app = TestApp::start();

    // 1. Full server: read-only methods, actions explicitly enabled for the test app only.
    let server = Server::start(
        app.hwnd,
        &["--enable-actions", "--allow-process", "rtdi-testapp.exe"],
    );
    let mut client = Client::connect(&server.addr);

    let pong = client.request("p1", TOKEN, "ping", serde_json::json!({}));
    assert_eq!(pong["schema"], "vortek.rtdi.adapter-reply.v1");
    assert_eq!(pong["ok"], true);
    assert_eq!(pong["result"]["pong"], true);

    // Context: schema, local_only, bounded selection, monitor/DPI, no password content.
    let context_reply = client.request(
        "c1",
        TOKEN,
        "context",
        serde_json::json!({"budget": 10, "stale_ms": 3000}),
    );
    assert_eq!(context_reply["ok"], true, "context reply: {context_reply}");
    let context: DesktopContext = serde_json::from_value(context_reply["result"].clone()).unwrap();
    assert!(context.validate().is_ok());
    assert_eq!(context.schema, "vortek.rtdi.desktop-context.v1");
    assert!(context.policy.local_only);
    assert!(context.selected.len() <= 10);
    assert!(context.monitor.is_some(), "monitor/DPI must be present");
    assert_eq!(context.foreground.as_ref().map(|f| f.process_name.as_deref()), Some(Some("rtdi-testapp.exe")));
    assert!(context.selected.iter().all(|c| c.reference.name != "Passwort"));
    assert!(context.selected.iter().all(|c| !c.reference.name.contains("Passwort")));

    // Reference resolution against a fresh snapshot of the test window.
    let action_ref = context
        .selected
        .iter()
        .find(|c| c.reference.name == "Aktion ausführen")
        .expect("action button in context")
        .reference
        .clone();
    let resolved = client.request("v1", TOKEN, "resolve", serde_json::json!({"ui_ref": action_ref}));
    assert_eq!(resolved["ok"], true, "resolve reply: {resolved}");
    assert_eq!(resolved["result"]["schema"], "vortek.rtdi.reference-check.v1");
    assert_eq!(resolved["result"]["valid"], true);
    let mut stale_ref = action_ref.clone();
    stale_ref.runtime_id = Some(vec![9_999_999]);
    let stale = client.request("v2", TOKEN, "resolve", serde_json::json!({"ui_ref": stale_ref}));
    assert_eq!(stale["result"]["valid"], false);
    assert_eq!(stale["result"]["reason"], "element_gone");
    let bad = client.request("v3", TOKEN, "resolve", serde_json::json!({"ui_ref": {"schema": "wrong"}}));
    assert_eq!(bad["schema"], "vortek.rtdi.adapter-error.v1");
    assert_eq!(bad["error"], "invalid_params");

    // Ask: deterministic local adapter answer, packet budget respected.
    let ask_reply = client.request(
        "a1",
        TOKEN,
        "ask",
        serde_json::json!({"question": "Wo ist die Schaltfläche Aktion ausführen?", "budget_bytes": 900}),
    );
    assert_eq!(ask_reply["ok"], true, "ask reply: {ask_reply}");
    assert_eq!(ask_reply["result"]["schema"], "vortek.rtdi.adapter-response.v1");
    assert_eq!(ask_reply["result"]["cloud_used"], false);
    assert_eq!(ask_reply["result"]["answered"], true);
    assert!(ask_reply["result"]["answer"].as_str().unwrap().contains("Aktion ausführen"));
    assert_eq!(ask_reply["result"]["packet"]["cloud_allowed"], false);
    assert!(ask_reply["result"]["packet"]["bytes_used"].as_u64().unwrap() <= 900);

    // Build an action request from a selected context reference.
    let button_ref = context
        .selected
        .iter()
        .find(|c| c.reference.name == "Aktion ausführen" && c.reference.role == "Button")
        .expect("button in context")
        .reference
        .clone();
    let action_params = |dry_run: bool, confirmed: bool| {
        let request = ActionRequest::new(button_ref.clone(), ActionKind::Invoke, None, dry_run, confirmed);
        serde_json::json!({ "action_request": serde_json::to_value(&request).unwrap() })
    };

    // Dry-run: validated, nothing executed.
    let dry = client.request("x1", TOKEN, "act", action_params(true, false));
    assert_eq!(dry["ok"], true, "dry reply: {dry}");
    assert_eq!(dry["result"]["status"], "dry_run");
    assert_eq!(dry["result"]["verification"]["verified"], false);

    // Unconfirmed: blocked.
    let unconfirmed = client.request("x2", TOKEN, "act", action_params(false, false));
    assert_eq!(unconfirmed["result"]["status"], "blocked");
    assert_eq!(unconfirmed["result"]["block_reason"], "confirmation_required");

    // Confirmed: executed and verified with a precise element change.
    let executed = client.request("x3", TOKEN, "act", action_params(false, true));
    assert_eq!(executed["ok"], true, "act reply: {executed}");
    assert_eq!(executed["result"]["schema"], "vortek.rtdi.action-result.v1");
    assert_eq!(executed["result"]["status"], "executed", "act result: {executed}");
    assert_eq!(executed["result"]["verification"]["verified"], true);
    let detail = executed["result"]["verification"]["detail"].as_str().unwrap();
    assert!(detail.contains("Zähler"), "detail must name the changed element: {detail}");
    let changed = executed["result"]["verification"]["changed_elements"].as_array().unwrap();
    assert!(
        changed.iter().any(|c| c.as_str().unwrap().contains("Zähler")),
        "changed elements must name the counter: {changed:?} (detail: {detail})"
    );

    // Another action request must target a non-button selector; request the
    // counter element through context to confirm the visible effect.
    let after = client.request("c2", TOKEN, "context", serde_json::json!({"budget": 16}));
    let after_ctx: DesktopContext = serde_json::from_value(after["result"].clone()).unwrap();
    assert!(after_ctx.selected.iter().any(|c| c.reference.name == "Zähler: 1"), "counter must show the effect");
    assert!(after_ctx.selected.iter().all(|c| c.reference.name != "Passwort"));

    // Protocol errors stay deterministic.
    let unknown = client.request("e1", TOKEN, "exec_shell", serde_json::json!({}));
    assert_eq!(unknown["schema"], "vortek.rtdi.adapter-error.v1");
    assert_eq!(unknown["error"], "unsupported_method");
    let invalid = client.exchange("{broken");
    assert_eq!(invalid["error"], "invalid_json");

    // Bad token closes the connection.
    let bad = client.request("e2", "wrong-token-0123456789", "ping", serde_json::json!({}));
    assert_eq!(bad["error"], "unauthorized");
    drop(client);
    server.finish();

    // 2. Default server is read-only: act is refused without --enable-actions.
    let readonly = Server::start(app.hwnd, &[]);
    let mut client = Client::connect(&readonly.addr);
    let refused = client.request("r1", TOKEN, "act", action_params(false, true));
    assert_eq!(refused["ok"], true, "refused reply: {refused}");
    assert_eq!(refused["result"]["status"], "blocked");
    assert_eq!(refused["result"]["block_reason"], "action_not_allowed");
    let pong = client.request("r2", TOKEN, "ping", serde_json::json!({}));
    assert_eq!(pong["ok"], true);
    drop(client);
    readonly.finish();
}
