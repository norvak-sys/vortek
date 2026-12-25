use crate::error::{VoiceError, VoiceResult};
use crate::providers::{BrainAdapter, BrainChunk, BrainMessage, BrainRequest, ProviderInfo};
use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;
use tokio::sync::mpsc;

/// V06B-HF01: build chat messages with bounded conversation history.
pub fn chat_messages(system_prompt: &str, history: &[BrainMessage], user_text: &str) -> Vec<Value> {
    let mut out = Vec::with_capacity(history.len() + 2);
    out.push(json!({ "role": "system", "content": system_prompt }));
    for msg in history.iter().rev().take(12).rev() {
        if matches!(msg.role.as_str(), "user" | "assistant") && !msg.content.trim().is_empty() {
            out.push(json!({ "role": msg.role, "content": msg.content }));
        }
    }
    out.push(json!({ "role": "user", "content": user_text }));
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

/// Incremental Server-Sent-Events decoder. Handles arbitrary byte chunk boundaries.
#[derive(Default)]
pub struct SseDecoder {
    buffer: Vec<u8>,
}

fn find_delimiter(buf: &[u8]) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    for delim in [&b"\r\n\r\n"[..], &b"\n\n"[..]] {
        if let Some(pos) = buf.windows(delim.len()).position(|w| w == delim) {
            match best {
                Some((p, _)) if p <= pos => {}
                _ => best = Some((pos, delim.len())),
            }
        }
    }
    best
}

impl SseDecoder {
    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        self.buffer.extend_from_slice(chunk);
        let mut events = Vec::new();
        while let Some((pos, len)) = find_delimiter(&self.buffer) {
            let block: Vec<u8> = self.buffer.drain(..pos + len).collect();
            let text = String::from_utf8_lossy(&block[..pos]);
            if let Some(event) = parse_block(&text) {
                events.push(event);
            }
        }
        events
    }
}

fn parse_block(block: &str) -> Option<SseEvent> {
    let mut event = None;
    let mut data_lines: Vec<&str> = Vec::new();
    for raw_line in block.split('\n') {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            event = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    if data_lines.is_empty() {
        return None;
    }
    Some(SseEvent {
        event,
        data: data_lines.join("\n"),
    })
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

fn http_error(status: u16, body: &str) -> VoiceError {
    let code = match status {
        401 | 403 => "invalid_api_key",
        404 => "not_found",
        409 => "jarvis_busy",
        429 => "daily_limit_exceeded",
        503 | 502 => "brain_unavailable",
        504 => "timeout",
        _ => "brain_error",
    };
    VoiceError {
        code: code.to_string(),
        message: format!("Gateway HTTP {status}: {}", truncate(body, 240)),
        retryable: status >= 500 || status == 429 || status == 409,
    }
}

fn validate_envelope(value: &Value) -> VoiceResult<(String, Value)> {
    let proto = value.get("proto").and_then(|v| v.as_str()).unwrap_or("");
    if proto != "ferrum.integration.v1" {
        return Err(VoiceError::new(
            "contract_unsupported",
            format!("unerwarteter Vertrag im Brain-Stream: '{proto}' (erwartet ferrum.integration.v1)"),
        ));
    }
    let kind = value
        .get("type")
        .and_then(|v| v.as_str())
        .ok_or_else(|| VoiceError::new("invalid_response", "Envelope ohne type"))?
        .to_string();
    let data = value.get("data").cloned().unwrap_or_else(|| json!({}));
    Ok((kind, data))
}

/// HF01: honest, non-blocking-ish (<=200 ms) reachability probe for HTTP brains.
fn brain_endpoint_reachable(base_url: &str) -> bool {
    let rest = base_url.split("://").nth(1).unwrap_or(base_url);
    let hostport = rest.split('/').next().unwrap_or(rest);
    let default_port = if base_url.starts_with("https://") { 443 } else { 80 };
    let addr = if hostport.matches(':').count() == 1 {
        hostport.to_string()
    } else {
        format!("{hostport}:{default_port}")
    };
    let Ok(addrs) = addr.to_socket_addrs() else {
        return false;
    };
    for socket in addrs.take(3) {
        if TcpStream::connect_timeout(&socket, Duration::from_millis(200)).is_ok() {
            return true;
        }
    }
    false
}

/// V06C-EARLY: Ollama runner hang diagnostics. A hung `/api/chat` request
/// (headers or stream stalled) ends as a retryable `brain_timeout`; the
/// adapter never switches model or provider on its own.
fn ollama_is_timeout(e: &reqwest::Error) -> bool {
    if e.is_timeout() {
        return true;
    }
    let text = e.to_string().to_lowercase();
    text.contains("timed out") || text.contains("timeout")
}

fn ollama_request_error(e: reqwest::Error) -> VoiceError {
    if ollama_is_timeout(&e) {
        VoiceError::retryable(
            "brain_timeout",
            "Ollama-Zeitlimit ueberschritten – Runner hat nicht geantwortet (kein Modell- oder Providerwechsel).",
        )
    } else {
        VoiceError::retryable("brain_unavailable", format!("Ollama nicht erreichbar: {e}"))
    }
}

fn brain_health_value(base_url: &str) -> Value {
    let ok = brain_endpoint_reachable(base_url);
    json!({
        "ok": ok,
        "endpoint": base_url,
        "detail": if ok { "Endpunkt erreichbar" } else { "Endpunkt nicht erreichbar" },
    })
}

async fn send_chunk(tx: &mpsc::Sender<BrainChunk>, chunk: BrainChunk) -> VoiceResult<()> {
    tx.send(chunk)
        .await
        .map_err(|_| VoiceError::cancelled())
}

/// JARVIS brain via Evolution Gateway `POST /v1/jarvis/ask` (ferrum.integration.v1 SSE).
pub struct JarvisBrainAdapter {
    client: reqwest::Client,
    base_url: String,
    token: String,
    timeout_ms: u64,
    info: ProviderInfo,
}

impl JarvisBrainAdapter {
    pub fn new(base_url: &str, token: String, timeout_ms: u64) -> VoiceResult<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .build()
            .map_err(|e| VoiceError::config(format!("HTTP-Client nicht anlegbar: {e}")))?;
        Ok(Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            token,
            timeout_ms: timeout_ms.max(1000),
            info: ProviderInfo {
                id: "jarvis-gateway".to_string(),
                provider: "ferrum-jarvis".to_string(),
                model: Some("e01b-stdio/1 via evolution-gateway".to_string()),
                mock: false,
                note: Some(format!("JARVIS ueber {base_url}/v1/jarvis/ask (ferrum.integration.v1 SSE); Timeout {timeout_ms} ms")),
            },
        })
    }

    /// CA07-D2: cognitive mode uses the same JarvisBrainAdapter transport
    /// against the local platform (`/v1/jarvis/ask`, port 19890) with the
    /// dedicated Voice-Channel-Token. No direct Ollama/Gateway path exists.
    pub fn cognitive(base_url: &str, token: String, timeout_ms: u64) -> VoiceResult<Self> {
        let mut adapter = Self::new(base_url, token, timeout_ms)?;
        adapter.info = ProviderInfo {
            id: "cognitive-runtime".to_string(),
            provider: "vortek-platform".to_string(),
            model: Some("cognitive_runtime".to_string()),
            mock: false,
            note: Some(format!(
                "Cognitive-Modus ueber {base_url}/v1/jarvis/ask (ferrum.integration.v1 SSE); kein direkter Ollama-/Gateway-Pfad, kein Fallback, kein Retry; Timeout {timeout_ms} ms"
            )),
        };
        Ok(adapter)
    }
}

/// CA07-D2: build the configured brain. In cognitive mode only the existing
/// JarvisBrainAdapter against the platform is allowed; direct Ollama/Gateway
/// calls and silent fallbacks are rejected by configuration and startup.
pub fn build_configured_brain(
    cfg: &crate::config::EngineConfig,
) -> VoiceResult<crate::providers::SharedBrain> {
    use std::sync::Arc;
    let provider = cfg.brain.provider.as_str();
    if provider == "mock" {
        return Ok(Arc::new(crate::providers::mock::MockBrain::new(8)));
    }
    let token_env = cfg.brain.token_env.as_str();
    let token = std::env::var(token_env).unwrap_or_default().trim().to_string();
    if provider == "cognitive" {
        if token_env == "FERRUM_GATEWAY_TOKEN" || token_env == cfg.server.token_env {
            return Err(VoiceError::config(
                "Cognitive-Modus braucht ein dediziertes Voice-Channel-Token (NORVAK_VOICE_CHANNEL_TOKEN), kein Gateway- oder Engine-Token",
            ));
        }
        if token.len() < 24 {
            return Err(VoiceError::config(format!(
                "Voice-Channel-Token fehlt oder ist zu kurz: Umgebungsvariable {token_env} setzen (mindestens 24 Zeichen)."
            )));
        }
        return Ok(Arc::new(JarvisBrainAdapter::cognitive(
            &cfg.brain.gateway_url,
            token,
            cfg.brain.timeout_ms,
        )?));
    }
    if token.is_empty() {
        return Err(VoiceError::config(format!(
            "Brain-Token fehlt: Umgebungsvariable {token_env} ist nicht gesetzt (start-voice.ps1 liest sie aus der Token-Datei)."
        )));
    }
    match provider {
        "jarvis" => Ok(Arc::new(JarvisBrainAdapter::new(
            &cfg.brain.gateway_url,
            token,
            cfg.brain.timeout_ms,
        )?)),
        "gateway" => Ok(Arc::new(GatewayChatBrainAdapter::new(
            &cfg.brain.gateway_url,
            token,
            cfg.brain.model.clone(),
            cfg.brain.system_prompt.clone(),
            cfg.brain.timeout_ms,
        )?)),
        "ollama" => Ok(Arc::new(OllamaBrainAdapter::new(
            &cfg.brain.gateway_url,
            cfg.brain.model.clone(),
            cfg.brain.system_prompt.clone(),
            cfg.brain.timeout_ms,
        )?)),
        other => Err(VoiceError::config(format!(
            "unbekannter Brain-Provider: {other} (mock | jarvis | gateway | ollama | cognitive)"
        ))),
    }
}

#[async_trait]
impl BrainAdapter for JarvisBrainAdapter {
    fn info(&self) -> ProviderInfo {
        self.info.clone()
    }

    fn health(&self) -> Value {
        brain_health_value(&self.base_url)
    }

    async fn respond(&self, request: BrainRequest, tx: mpsc::Sender<BrainChunk>) -> VoiceResult<()> {
        let url = format!("{}/v1/jarvis/ask", self.base_url);
        let response = self
            .client
            .post(&url)
            .bearer_auth(&self.token)
            .header("Accept", "text/event-stream")
            .timeout(Duration::from_millis(self.timeout_ms))
            .json(&json!({
                "text": request.text,
                "requestId": request.turn_id,
                "voice": true,
                "stream": true
            }))
            .send()
            .await
            .map_err(|e| VoiceError::retryable("brain_unavailable", format!("JARVIS/Gateway nicht erreichbar: {e}")))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(http_error(status.as_u16(), &body));
        }
        let mut stream = response.bytes_stream();
        let mut decoder = SseDecoder::default();
        let mut any_delta = false;
        let mut finished = false;
        while let Some(chunk) = stream.next().await {
            let bytes = match chunk {
                Ok(b) => b,
                Err(e) => {
                    return Err(VoiceError::retryable("brain_stream_failed", format!("SSE-Lesefehler: {e}")));
                }
            };
            for ev in decoder.push(&bytes) {
                let payload = ev.data.trim();
                if payload.is_empty() || payload == "[DONE]" {
                    continue;
                }
                let value: Value = serde_json::from_str(payload).map_err(|e| {
                    VoiceError::new("invalid_response", format!("SSE-Ereignis kein JSON: {e}"))
                })?;
                let (kind, data) = validate_envelope(&value)?;
                match kind.as_str() {
                    "assistant.state" => {
                        // State transitions are owned by the voice engine; the envelope is valid.
                    }
                    "assistant.delta" => {
                        if let Some(text) = data.get("text").and_then(|v| v.as_str()) {
                            if !text.is_empty() {
                                any_delta = true;
                                send_chunk(&tx, BrainChunk::Delta(text.to_string())).await?;
                            }
                        }
                    }
                    "assistant.done" => {
                        if !any_delta {
                            if let Some(text) = data.get("text").and_then(|v| v.as_str()) {
                                if !text.is_empty() {
                                    any_delta = true;
                                    send_chunk(&tx, BrainChunk::Delta(text.to_string())).await?;
                                }
                            }
                        }
                        let meta = json!({
                            "kind": data.get("kind"),
                            "displayText": data.get("displayText"),
                            "trusted": data.get("trusted"),
                            "source": data.get("source"),
                            "mode": data.get("mode"),
                            // Actual inference route as reported by the brain (conversation monitor).
                            "provider": data.get("provider"),
                            "model": data.get("model"),
                            "routeReason": data.get("routeReason"),
                            "gpu": data.get("gpu"),
                            // RTDI-07: readable action status for the conversation monitor.
                            "actionStatus": data.get("actionStatus"),
                        });
                        send_chunk(&tx, BrainChunk::Done { meta: Some(meta) }).await?;
                        finished = true;
                    }
                    "assistant.error" => {
                        let code = data.get("code").and_then(|v| v.as_str()).unwrap_or("brain_error");
                        let message = data.get("message").and_then(|v| v.as_str()).unwrap_or("JARVIS-Fehler");
                        let retryable = data.get("retryable").and_then(|v| v.as_bool()).unwrap_or(false);
                        send_chunk(
                            &tx,
                            BrainChunk::Error(VoiceError {
                                code: code.to_string(),
                                message: message.to_string(),
                                retryable,
                            }),
                        )
                        .await?;
                        finished = true;
                    }
                    _ => {}
                }
            }
            if finished {
                break;
            }
        }
        if !finished {
            // CA07-D4B: EOF without assistant.done or assistant.error is an
            // incomplete stream, even if deltas were received. EOF alone is
            // never a successful end and must not emit a Done chunk.
            return Err(VoiceError::new(
                "brain_stream_incomplete",
                "JARVIS-Stream endete ohne assistant.done oder assistant.error",
            ));
        }
        Ok(())
    }
}

/// OpenAI-compatible gateway chat adapter (`POST /v1/chat/completions`, SSE).
pub struct GatewayChatBrainAdapter {
    client: reqwest::Client,
    base_url: String,
    token: String,
    model: String,
    system_prompt: String,
    timeout_ms: u64,
    info: ProviderInfo,
}

impl GatewayChatBrainAdapter {
    pub fn new(
        base_url: &str,
        token: String,
        model: String,
        system_prompt: String,
        timeout_ms: u64,
    ) -> VoiceResult<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .build()
            .map_err(|e| VoiceError::config(format!("HTTP-Client nicht anlegbar: {e}")))?;
        let info = ProviderInfo {
            id: "gateway-chat".to_string(),
            provider: "evolution-gateway".to_string(),
            model: Some(model.clone()),
            mock: false,
            note: Some(format!(
                "OpenAI-kompatibler Chat-Stream ueber {base_url}/v1/chat/completions"
            )),
        };
        Ok(Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            token,
            model,
            system_prompt,
            timeout_ms,
            info,
        })
    }
}

#[async_trait]
impl BrainAdapter for GatewayChatBrainAdapter {
    fn info(&self) -> ProviderInfo {
        self.info.clone()
    }

    fn health(&self) -> Value {
        brain_health_value(&self.base_url)
    }

    async fn respond(&self, request: BrainRequest, tx: mpsc::Sender<BrainChunk>) -> VoiceResult<()> {
        let url = format!("{}/v1/chat/completions", self.base_url);
        let response = self
            .client
            .post(&url)
            .bearer_auth(&self.token)
            .header("Accept", "text/event-stream")
            .timeout(Duration::from_millis(self.timeout_ms.max(1000)))
            .json(&json!({
                "model": self.model,
                "stream": true,
                "messages": chat_messages(&self.system_prompt, &request.history, &request.text)
            }))
            .send()
            .await
            .map_err(|e| VoiceError::retryable("brain_unavailable", format!("Gateway nicht erreichbar: {e}")))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(http_error(status.as_u16(), &body));
        }
        let mut stream = response.bytes_stream();
        let mut decoder = SseDecoder::default();
        let mut any_delta = false;
        let mut done = false;
        while let Some(chunk) = stream.next().await {
            let bytes = chunk.map_err(|e| VoiceError::retryable("brain_stream_failed", format!("SSE-Lesefehler: {e}")))?;
            for ev in decoder.push(&bytes) {
                let payload = ev.data.trim();
                if payload.is_empty() {
                    continue;
                }
                if payload == "[DONE]" {
                    done = true;
                    continue;
                }
                let value: Value = serde_json::from_str(payload)
                    .map_err(|e| VoiceError::new("invalid_response", format!("SSE-Ereignis kein JSON: {e}")))?;
                if let Some(err) = value.get("error") {
                    let message = err
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Gateway-Streamfehler");
                    return Err(VoiceError::retryable("brain_error", message.to_string()));
                }
                if let Some(choice) = value.pointer("/choices/0") {
                    if let Some(text) = choice.pointer("/delta/content").and_then(|v| v.as_str()) {
                        if !text.is_empty() {
                            any_delta = true;
                            send_chunk(&tx, BrainChunk::Delta(text.to_string())).await?;
                        }
                    }
                    if let Some(reason) = choice.get("finish_reason").and_then(|v| v.as_str()) {
                        if !reason.is_empty() {
                            done = true;
                        }
                    }
                }
            }
            if done {
                break;
            }
        }
        if any_delta || done {
            send_chunk(&tx, BrainChunk::Done { meta: Some(json!({ "provider": "gateway" })) }).await?;
            Ok(())
        } else {
            Err(VoiceError::retryable("brain_error", "Gateway-Stream endete ohne Antwort"))
        }
    }
}

/// V05B: local Ollama native chat stream (`POST /api/chat`, NDJSON) with
/// `think: false`. Thinking tokens are never forwarded to TTS. This gives a
/// fast first content token for Qwen3 8B without an OpenAI compatibility hop.
pub struct OllamaBrainAdapter {
    client: reqwest::Client,
    base_url: String,
    model: String,
    system_prompt: String,
    timeout_ms: u64,
    info: ProviderInfo,
}

impl OllamaBrainAdapter {
    pub fn new(
        base_url: &str,
        model: String,
        system_prompt: String,
        timeout_ms: u64,
    ) -> VoiceResult<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .build()
            .map_err(|e| VoiceError::config(format!("HTTP-Client nicht anlegbar: {e}")))?;
        let info = ProviderInfo {
            id: "ollama-chat".to_string(),
            provider: "ollama".to_string(),
            model: Some(model.clone()),
            mock: false,
            note: Some(format!(
                "Lokaler Ollama-Chat-Stream {base_url}/api/chat (think=false, NDJSON)"
            )),
        };
        Ok(Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            model,
            system_prompt,
            timeout_ms: timeout_ms.max(1000),
            info,
        })
    }
}

/// Parses one NDJSON line from Ollama `/api/chat`. Returns `None` for empty or
/// thinking-only lines.
pub fn ollama_line_event(line: &str) -> Option<Result<(Option<String>, bool), VoiceError>> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
        return Some(Err(VoiceError::new(
            "invalid_response",
            "Ollama-Streamzeile ist kein JSON",
        )));
    };
    if let Some(err) = value.get("error").and_then(|v| v.as_str()) {
        return Some(Err(VoiceError::retryable("brain_error", err.to_string())));
    }
    let done = value.get("done").and_then(|v| v.as_bool()).unwrap_or(false);
    let content = value
        .pointer("/message/content")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if content.is_empty() && !done {
        return None;
    }
    Some(Ok((if content.is_empty() { None } else { Some(content) }, done)))
}

#[async_trait]
impl BrainAdapter for OllamaBrainAdapter {
    fn info(&self) -> ProviderInfo {
        self.info.clone()
    }

    fn health(&self) -> Value {
        brain_health_value(&self.base_url)
    }

    async fn respond(&self, request: BrainRequest, tx: mpsc::Sender<BrainChunk>) -> VoiceResult<()> {
        let url = format!("{}/api/chat", self.base_url);
        let response = self
            .client
            .post(&url)
            .timeout(Duration::from_millis(self.timeout_ms))
            .json(&json!({
                "model": self.model,
                "stream": true,
                "think": false,
                "messages": chat_messages(&self.system_prompt, &request.history, &request.text)
            }))
            .send()
            .await
            .map_err(ollama_request_error)?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(http_error(status.as_u16(), &body));
        }
        let mut stream = response.bytes_stream();
        let mut buffer: Vec<u8> = Vec::new();
        let mut any_delta = false;
        let mut done = false;
        while let Some(chunk) = stream.next().await {
            let bytes = chunk.map_err(|e| {
                if ollama_is_timeout(&e) {
                    VoiceError::retryable(
                        "brain_timeout",
                        "Ollama-Zeitlimit waehrend der Antwort ueberschritten – Stream kontrolliert beendet (kein Modell- oder Providerwechsel).",
                    )
                } else {
                    VoiceError::retryable("brain_stream_failed", format!("NDJSON-Lesefehler: {e}"))
                }
            })?;
            buffer.extend_from_slice(&bytes);
            while let Some(pos) = buffer.iter().position(|b| *b == b'\n') {
                let line_bytes: Vec<u8> = buffer.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&line_bytes);
                if let Some(parsed) = ollama_line_event(&line) {
                    match parsed? {
                        (Some(text), _) => {
                            if !text.is_empty() {
                                any_delta = true;
                                send_chunk(&tx, BrainChunk::Delta(text)).await?;
                            }
                        }
                        (None, true) => {
                            done = true;
                        }
                        _ => {}
                    }
                }
                if done {
                    break;
                }
            }
            if done {
                break;
            }
        }
        if !done && !buffer.is_empty() {
            let line = String::from_utf8_lossy(&buffer);
            if let Some(parsed) = ollama_line_event(&line) {
                let (content, d) = parsed?;
                if let Some(text) = content {
                    if !text.is_empty() {
                        any_delta = true;
                        send_chunk(&tx, BrainChunk::Delta(text)).await?;
                    }
                }
                if d {
                    done = true;
                }
            }
        }
        if any_delta || done {
            send_chunk(
                &tx,
                BrainChunk::Done {
                    meta: Some(json!({ "provider": "ollama", "model": self.model, "think": false })),
                },
            )
            .await?;
            Ok(())
        } else {
            Err(VoiceError::retryable("brain_error", "Ollama-Stream endete ohne Antwort"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_decoder_handles_split_chunks_and_utf8() {
        let mut dec = SseDecoder::default();
        let msg = "data: {\"text\":\"Grüße\"}\n\ndata: {\"text\":\"zwei\"}\n\n";
        let bytes = msg.as_bytes();
        // split in the middle of a UTF-8 sequence and in the middle of an event
        let split = msg.find("ü").unwrap() + 1;
        assert!(dec.push(&bytes[..split]).is_empty());
        let out = dec.push(&bytes[split..]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].data, "{\"text\":\"Grüße\"}");
        assert_eq!(out[1].data, "{\"text\":\"zwei\"}");
    }

    #[test]
    fn sse_decoder_handles_crlf_comments_and_event_name() {
        let mut dec = SseDecoder::default();
        let out = dec.push(b": keepalive\r\n\r\nevent: assistant.delta\r\ndata: {\"a\":1}\r\n\r\n");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].event.as_deref(), Some("assistant.delta"));
        assert_eq!(out[0].data, "{\"a\":1}");
    }

    #[test]
    fn ollama_line_parser_ignores_thinking_and_emits_content() {
        let thinking_only = r#"{"message":{"role":"assistant","content":"","thinking":"secret plan"},"done":false}"#;
        assert!(ollama_line_event(thinking_only).is_none());
        let content = r#"{"message":{"role":"assistant","content":"Hallo "},"done":false}"#;
        match ollama_line_event(content) {
            Some(Ok((Some(text), false))) => assert_eq!(text, "Hallo "),
            _ => panic!("content line not parsed"),
        }
        let done = r#"{"message":{"role":"assistant","content":""},"done":true}"#;
        match ollama_line_event(done) {
            Some(Ok((None, true))) => {}
            _ => panic!("done line not parsed"),
        }
        let err = r#"{"error":"model not found"}"#;
        assert!(matches!(ollama_line_event(err), Some(Err(_))));
    }

    #[test]
    fn chat_messages_keep_system_history_and_current_turn() {
        let history = vec![
            BrainMessage { role: "user".to_string(), content: "Erzähl mir einen Witz".to_string() },
            BrainMessage { role: "assistant".to_string(), content: "Warum können Geister so schlecht lügen?".to_string() },
            BrainMessage { role: "user".to_string(), content: "   ".to_string() },
        ];
        let msgs = chat_messages("SYSTEM", &history, "Warum?");
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[1]["content"], "Erzähl mir einen Witz");
        assert_eq!(msgs[2]["role"], "assistant");
        assert_eq!(msgs[3]["content"], "Warum?");
        let bound = chat_messages("S", &vec![BrainMessage { role: "user".into(), content: "x".into() }; 20], "Jetzt");
        assert_eq!(bound.len(), 14, "history is bounded to the last 12 messages plus system/current");
        assert_eq!(bound.last().unwrap()["content"], "Jetzt");
    }

    #[test]
    fn default_prompt_demands_execution_and_context_followups() {
        let prompt = crate::config::BrainConfig::default().system_prompt;
        assert!(prompt.contains("tue das selbst"));
        assert!(prompt.contains("Gespraechskontext") || prompt.contains("Gesprächskontext"));
        assert!(prompt.contains("Ja, Nein oder Warum"));
    }

    #[test]
    fn envelope_validation_rejects_wrong_proto() {
        let err = validate_envelope(&json!({"proto":"ferrum.integration.v2","type":"assistant.delta","data":{}}))
            .unwrap_err();
        assert_eq!(err.code, "contract_unsupported");
        let ok = validate_envelope(&json!({"proto":"ferrum.integration.v1","type":"assistant.delta","data":{}}))
            .unwrap();
        assert_eq!(ok.0, "assistant.delta");
    }
}
