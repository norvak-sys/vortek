//! Loopback JSONL adapter for a local cognitive runtime.
//!
//! Protocol: one JSON object per line over TCP on `127.0.0.1` only. Every
//! request carries a shared token (from `RTDI_ADAPTER_TOKEN`, at least 16
//! characters) and is answered by exactly one reply or error line.
//!
//! Read-only by default: `act` requests are answered with a blocked
//! `action_not_allowed` result unless the server is started explicitly with
//! action support and a non-empty process allowlist. Context is always
//! `local_only`; nothing is sent to the network.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::action::{ActionPolicy, ActionRequest, ActionResult, BlockReason, CancelToken};
use crate::cognitive::IsolatedCognitiveAdapter;
use crate::context::{
    DesktopContext, DEFAULT_BUDGET_ELEMENTS, DEFAULT_STALE_AFTER_MS, MAX_BUDGET_ELEMENTS,
};
use crate::reference::UiRef;

pub const SCHEMA_ADAPTER_LISTEN: &str = "vortek.rtdi.adapter-listen.v1";
pub const SCHEMA_ADAPTER_REQUEST: &str = "vortek.rtdi.adapter-request.v1";
pub const SCHEMA_ADAPTER_REPLY: &str = "vortek.rtdi.adapter-reply.v1";
pub const SCHEMA_ADAPTER_ERROR: &str = "vortek.rtdi.adapter-error.v1";
pub const SCHEMA_REFERENCE_CHECK: &str = "vortek.rtdi.reference-check.v1";
/// Minimum token length. Shorter tokens are rejected at bind time.
pub const MIN_TOKEN_LEN: usize = 16;
/// Default maximum bytes per JSONL line.
pub const MAX_LINE_BYTES: usize = 16 * 1024;
/// Upper bound for the line limit.
pub const MAX_LINE_BYTES_LIMIT: usize = 1024 * 1024;
/// Default maximum requests per connection.
pub const MAX_REQUESTS_PER_CONNECTION: usize = 64;

/// Result of resolving a stable element reference against a fresh tree walk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferenceCheck {
    pub schema: String,
    pub valid: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl ReferenceCheck {
    pub fn valid() -> Self {
        Self {
            schema: SCHEMA_REFERENCE_CHECK.to_string(),
            valid: true,
            reason: None,
        }
    }
    pub fn invalid(reason: &str) -> Self {
        Self {
            schema: SCHEMA_REFERENCE_CHECK.to_string(),
            valid: false,
            reason: Some(reason.to_string()),
        }
    }
}

/// Backend that supplies desktop context and executes (already gated) actions.
pub trait AdapterBackend: Send {
    /// Build a validated desktop context.
    fn context(
        &self,
        hwnd: Option<u64>,
        budget_elements: u32,
        stale_after_ms: u64,
        seq: u64,
    ) -> Result<DesktopContext, String>;
    /// Resolve a stable element reference against a fresh snapshot.
    fn resolve(&self, reference: &UiRef) -> Result<ReferenceCheck, String>;
    /// Execute or dry-run an action request under the configured policy.
    fn action(
        &self,
        request: &ActionRequest,
        policy: &ActionPolicy,
        cancel: &CancelToken,
    ) -> ActionResult;
}

/// Server configuration. Fail-closed defaults: actions disabled, empty allowlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterConfig {
    pub token: String,
    pub enable_actions: bool,
    pub policy: ActionPolicy,
    pub max_line_bytes: usize,
    pub max_requests_per_connection: usize,
}

impl AdapterConfig {
    pub fn new(token: impl Into<String>, enable_actions: bool, policy: ActionPolicy) -> Self {
        Self {
            token: token.into(),
            enable_actions,
            policy,
            max_line_bytes: MAX_LINE_BYTES,
            max_requests_per_connection: MAX_REQUESTS_PER_CONNECTION,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.token.len() < MIN_TOKEN_LEN {
            return Err(format!("adapter token must have at least {MIN_TOKEN_LEN} characters"));
        }
        if self.max_line_bytes < 256 || self.max_line_bytes > MAX_LINE_BYTES_LIMIT {
            return Err(format!(
                "max_line_bytes must be 256..={MAX_LINE_BYTES_LIMIT}"
            ));
        }
        if self.max_requests_per_connection == 0 || self.max_requests_per_connection > 10_000 {
            return Err("max_requests_per_connection must be 1..=10000".into());
        }
        if self.enable_actions && self.policy.allowed_processes.is_empty() {
            return Err("enable_actions requires a non-empty process allowlist".into());
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
struct Envelope {
    #[serde(default)]
    schema: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    token: String,
    #[serde(default)]
    method: String,
    #[serde(default)]
    params: Value,
}

fn ok_line(id: &str, result: Value) -> String {
    serde_json::to_string(&json!({
        "schema": SCHEMA_ADAPTER_REPLY,
        "id": id,
        "ok": true,
        "result": result,
    }))
    .unwrap_or_else(|_| error_line(id, "serialize_failed", None))
}

pub fn error_line(id: &str, code: &str, detail: Option<&str>) -> String {
    let mut value = json!({
        "schema": SCHEMA_ADAPTER_ERROR,
        "id": id,
        "ok": false,
        "error": code,
    });
    if let Some(detail) = detail {
        if let Some(obj) = value.as_object_mut() {
            obj.insert("detail".into(), Value::String(detail.to_string()));
        }
    }
    serde_json::to_string(&value).unwrap_or_else(|_| {
        r#"{"schema":"vortek.rtdi.adapter-error.v1","id":"","ok":false,"error":"serialize_failed"}"#
            .to_string()
    })
}

fn token_matches(expected: &str, provided: &str) -> bool {
    let a = expected.as_bytes();
    let b = provided.as_bytes();
    if a.len() != b.len() || a.is_empty() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// Handle one JSONL request line. Returns `(reply_line, close_connection)`.
pub fn handle_request_line(
    line: &str,
    config: &AdapterConfig,
    backend: &dyn AdapterBackend,
    seq: &AtomicU64,
) -> (String, bool) {
    if line.len() > config.max_line_bytes {
        return (error_line("", "line_too_large", None), true);
    }
    let envelope: Envelope = match serde_json::from_str(line) {
        Ok(env) => env,
        Err(_) => return (error_line("", "invalid_json", None), false),
    };
    let id = envelope.id.as_str();
    if envelope.schema != SCHEMA_ADAPTER_REQUEST {
        return (error_line(id, "invalid_schema", None), false);
    }
    if !token_matches(&config.token, &envelope.token) {
        // Unauthorized connections are closed immediately.
        return (error_line(id, "unauthorized", None), true);
    }
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_graphic()) {
        return (error_line("", "invalid_id", None), false);
    }
    let params = &envelope.params;
    match envelope.method.as_str() {
        "ping" => (ok_line(id, json!({ "pong": true })), false),
        "context" => {
            let hwnd = params.get("hwnd").and_then(Value::as_u64);
            let budget = params
                .get("budget")
                .and_then(Value::as_u64)
                .unwrap_or(u64::from(DEFAULT_BUDGET_ELEMENTS));
            if budget == 0 || budget > u64::from(MAX_BUDGET_ELEMENTS) {
                return (
                    error_line(
                        id,
                        "invalid_params",
                        Some(&format!("budget must be 1..={MAX_BUDGET_ELEMENTS}")),
                    ),
                    false,
                );
            }
            let stale_ms = params
                .get("stale_ms")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_STALE_AFTER_MS);
            if !(100..=60_000).contains(&stale_ms) {
                return (
                    error_line(id, "invalid_params", Some("stale_ms must be 100..=60000")),
                    false,
                );
            }
            let next_seq = seq.fetch_add(1, Ordering::SeqCst) + 1;
            match backend.context(hwnd, budget as u32, stale_ms, next_seq) {
                Ok(context) => match context.validate() {
                    Ok(()) => match serde_json::to_value(&context) {
                        Ok(value) => (ok_line(id, value), false),
                        Err(_) => (error_line(id, "serialize_failed", None), false),
                    },
                    Err(err) => (error_line(id, "validation_failed", Some(&err)), false),
                },
                Err(err) => (error_line(id, "backend_error", Some(&err)), false),
            }
        }
        "ask" => {
            let question = params
                .get("question")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if question.is_empty() || question.len() > 500 {
                return (
                    error_line(id, "invalid_params", Some("question must be 1..=500 bytes")),
                    false,
                );
            }
            let budget_bytes = params
                .get("budget_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(1800);
            if !(200..=8192).contains(&budget_bytes) {
                return (
                    error_line(id, "invalid_params", Some("budget_bytes must be 200..=8192")),
                    false,
                );
            }
            let hwnd = params.get("hwnd").and_then(Value::as_u64);
            let next_seq = seq.fetch_add(1, Ordering::SeqCst) + 1;
            match backend.context(
                hwnd,
                DEFAULT_BUDGET_ELEMENTS,
                DEFAULT_STALE_AFTER_MS,
                next_seq,
            ) {
                Ok(context) => match context.validate() {
                    Ok(()) => {
                        let response =
                            IsolatedCognitiveAdapter::answer(&question, &context, budget_bytes as usize);
                        match serde_json::to_value(&response) {
                            Ok(value) => (ok_line(id, value), false),
                            Err(_) => (error_line(id, "serialize_failed", None), false),
                        }
                    }
                    Err(err) => (error_line(id, "validation_failed", Some(&err)), false),
                },
                Err(err) => (error_line(id, "backend_error", Some(&err)), false),
            }
        }
        "resolve" => {
            let reference_value = params.get("ui_ref").cloned().unwrap_or(Value::Null);
            let reference: UiRef = match serde_json::from_value(reference_value) {
                Ok(reference) => reference,
                Err(_) => {
                    return (
                        error_line(id, "invalid_params", Some("ui_ref missing or invalid")),
                        false,
                    )
                }
            };
            if reference.schema != crate::reference::SCHEMA_UI_REF {
                return (
                    error_line(id, "invalid_params", Some("ui_ref schema invalid")),
                    false,
                );
            }
            match backend.resolve(&reference) {
                Ok(check) => match serde_json::to_value(&check) {
                    Ok(value) => (ok_line(id, value), false),
                    Err(_) => (error_line(id, "serialize_failed", None), false),
                },
                Err(err) => (error_line(id, "backend_error", Some(&err)), false),
            }
        }
        "act" => {
            let request_value = params.get("action_request").cloned().unwrap_or(Value::Null);
            let request: ActionRequest = match serde_json::from_value(request_value) {
                Ok(request) => request,
                Err(_) => {
                    return (
                        error_line(id, "invalid_params", Some("action_request missing or invalid")),
                        false,
                    )
                }
            };
            let result = if !config.enable_actions {
                ActionResult::blocked(
                    &request,
                    BlockReason::ActionNotAllowed,
                    0,
                    false,
                    Some(request.target.clone()),
                )
            } else {
                backend.action(&request, &config.policy, &CancelToken::new())
            };
            match serde_json::to_value(&result) {
                Ok(value) => (ok_line(id, value), false),
                Err(_) => (error_line(id, "serialize_failed", None), false),
            }
        }
        _ => (error_line(id, "unsupported_method", None), false),
    }
}

enum LineRead {
    Line(String),
    TooLong,
}

fn read_bounded_line(reader: &mut BufReader<TcpStream>, max: usize) -> io::Result<Option<LineRead>> {
    let mut out: Vec<u8> = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if out.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|b| *b == b'\n') {
            out.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            if out.len() > max {
                return Ok(Some(LineRead::TooLong));
            }
            break;
        }
        let len = available.len();
        if out.len() + len > max {
            reader.consume(len);
            return Ok(Some(LineRead::TooLong));
        }
        out.extend_from_slice(available);
        reader.consume(len);
    }
    if out.len() > max {
        return Ok(Some(LineRead::TooLong));
    }
    match String::from_utf8(out) {
        Ok(mut text) => {
            if text.ends_with('\r') {
                text.pop();
            }
            Ok(Some(LineRead::Line(text)))
        }
        Err(_) => Err(io::Error::new(io::ErrorKind::InvalidData, "invalid utf8")),
    }
}

/// Loopback TCP JSONL server. Connections are handled one at a time.
pub struct AdapterServer {
    listener: TcpListener,
    config: AdapterConfig,
    backend: Box<dyn AdapterBackend>,
    seq: AtomicU64,
}

impl AdapterServer {
    /// Bind a loopback server. Non-loopback addresses and weak tokens fail closed.
    pub fn bind(
        addr: SocketAddr,
        config: AdapterConfig,
        backend: Box<dyn AdapterBackend>,
    ) -> Result<Self, String> {
        config.validate()?;
        if !addr.ip().is_loopback() {
            return Err("bind address must be loopback (127.0.0.1)".into());
        }
        let listener = TcpListener::bind(addr).map_err(|e| format!("bind {addr}: {e}"))?;
        Ok(Self {
            listener,
            config,
            backend,
            seq: AtomicU64::new(0),
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr, String> {
        self.listener.local_addr().map_err(|e| e.to_string())
    }

    /// Serve connections. `max_connections` limits the total count (for tests).
    pub fn serve(&self, max_connections: Option<u64>) -> Result<u64, String> {
        let mut handled = 0u64;
        loop {
            if let Some(limit) = max_connections {
                if handled >= limit {
                    break;
                }
            }
            let (stream, _peer) = self.listener.accept().map_err(|e| format!("accept: {e}"))?;
            let _ = stream.set_nodelay(true);
            self.handle_connection(stream);
            handled += 1;
        }
        Ok(handled)
    }

    fn handle_connection(&self, stream: TcpStream) {
        let Ok(read_half) = stream.try_clone() else {
            return;
        };
        let mut reader = BufReader::new(read_half);
        let mut writer = stream;
        for _ in 0..self.config.max_requests_per_connection {
            match read_bounded_line(&mut reader, self.config.max_line_bytes) {
                Ok(Some(LineRead::Line(line))) => {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let (reply, close) = handle_request_line(
                        &line,
                        &self.config,
                        self.backend.as_ref(),
                        &self.seq,
                    );
                    if write_line(&mut writer, &reply).is_err() || close {
                        break;
                    }
                }
                Ok(Some(LineRead::TooLong)) => {
                    let _ = write_line(&mut writer, &error_line("", "line_too_large", None));
                    break;
                }
                Ok(None) => break,
                Err(_) => {
                    let _ = write_line(&mut writer, &error_line("", "invalid_json", None));
                    break;
                }
            }
        }
        // Half-close the write side, then drain a bounded amount of pending
        // input so the peer reads the last reply reliably (an immediate full
        // close with unread input would reset the connection on Windows).
        let _ = writer.shutdown(Shutdown::Write);
        let _ = writer.set_read_timeout(Some(Duration::from_millis(100)));
        let mut sink = [0u8; 1024];
        let mut drained = 0usize;
        while drained < 64 * 1024 {
            match reader.read(&mut sink) {
                Ok(0) | Err(_) => break,
                Ok(n) => drained += n,
            }
        }
    }
}

fn write_line(writer: &mut TcpStream, line: &str) -> io::Result<()> {
    writer.write_all(line.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()
}
