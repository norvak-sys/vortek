//! NVIDIA NIM provider adapter (NVIDIA-hosted, OpenAI-compatible inference).
//!
//! The gateway owns fallback order, circuit breaking, request budgets and SSE
//! framing. This adapter only speaks to one NVIDIA API Catalog / NIM endpoint:
//! `POST <base_url>/chat/completions` with a bearer token.
//!
//! Security and diagnostics:
//! - the API key is never logged, never part of a request body and never kept
//!   in a `Debug` representation;
//! - upstream error bodies are reduced to a short message and the configured
//!   key plus any `nvapi-...` token is redacted;
//! - cancellation is cooperative: dropping the request or stream future drops
//!   the underlying HTTP request and closes the upstream connection.

use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::header::{HeaderMap, RETRY_AFTER};
use serde_json::{json, Value};

use crate::{
    error::ProviderError,
    provider::{Provider, ProviderStream},
    types::{ChatRequest, ChatResponse, StreamChunk},
};

/// Default hosted NVIDIA API Catalog base URL. It ends with `/v1`; the
/// adapter appends `/chat/completions`.
pub const DEFAULT_BASE_URL: &str = "https://integrate.api.nvidia.com/v1";
/// Default environment variable that holds the NVIDIA API key.
pub const DEFAULT_API_KEY_ENV: &str = "NVIDIA_API_KEY";

/// Structured classification of an NVIDIA HTTP failure status. The existing
/// gateway `ProviderError` enum is reused unchanged; the kind is carried as
/// the leading token of the `ProviderError::Http` body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvidiaErrorKind {
    InvalidRequest,
    Authentication,
    PermissionDenied,
    ModelNotFound,
    RateLimited,
    Pending,
    ServerError,
    Http,
}

impl NvidiaErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::Authentication => "authentication",
            Self::PermissionDenied => "permission_denied",
            Self::ModelNotFound => "model_not_found",
            Self::RateLimited => "rate_limited",
            Self::Pending => "pending",
            Self::ServerError => "server_error",
            Self::Http => "http_error",
        }
    }
}

pub fn classify_status(status: u16) -> NvidiaErrorKind {
    match status {
        202 => NvidiaErrorKind::Pending,
        400 | 422 => NvidiaErrorKind::InvalidRequest,
        401 => NvidiaErrorKind::Authentication,
        402 | 403 => NvidiaErrorKind::PermissionDenied,
        404 => NvidiaErrorKind::ModelNotFound,
        429 => NvidiaErrorKind::RateLimited,
        500..=599 => NvidiaErrorKind::ServerError,
        _ => NvidiaErrorKind::Http,
    }
}

pub struct NvidiaProvider {
    name: String,
    base_url: String,
    model: String,
    api_key: Option<String>,
    requires_key: bool,
    timeout: Duration,
    enable_thinking: Option<bool>,
    max_tokens: Option<u32>,
    client: reqwest::Client,
}

impl NvidiaProvider {
    pub fn new(
        name: String,
        base_url: String,
        model: String,
        api_key: Option<String>,
        timeout: Duration,
    ) -> Result<Self, ProviderError> {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|error| {
                ProviderError::Unavailable(format!("could not build NVIDIA HTTP client: {error}"))
            })?;
        Ok(Self {
            name,
            base_url: base_url.trim().trim_end_matches('/').to_string(),
            model,
            api_key,
            requires_key: true,
            timeout,
            enable_thinking: None,
            max_tokens: None,
            client,
        })
    }

    /// Mark whether a missing key should disable this provider.
    pub fn with_requires_key(mut self, requires_key: bool) -> Self {
        self.requires_key = requires_key;
        self
    }

    /// Optional NVIDIA NIM request options. `enable_thinking` is sent as
    /// `chat_template_kwargs.enable_thinking`; `max_tokens` caps the answer.
    /// Both stay absent unless explicitly configured for this provider.
    pub fn with_request_options(
        mut self,
        enable_thinking: Option<bool>,
        max_tokens: Option<u32>,
    ) -> Self {
        self.enable_thinking = enable_thinking;
        self.max_tokens = max_tokens;
        self
    }

    fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.base_url)
    }

    fn request_builder(&self, request: &ChatRequest, stream: bool) -> reqwest::RequestBuilder {
        let mut payload = json!({
            "model": self.model,
            "messages": request.messages,
            "stream": stream,
        });
        if let Some(temperature) = request.temperature {
            payload["temperature"] = json!(temperature);
        }
        if let Some(enable_thinking) = self.enable_thinking {
            payload["chat_template_kwargs"] = json!({"enable_thinking": enable_thinking});
        }
        if let Some(max_tokens) = self.max_tokens {
            payload["max_tokens"] = json!(max_tokens);
        }
        let mut builder = self.client.post(self.endpoint()).json(&payload);
        if stream {
            builder = builder.header(reqwest::header::ACCEPT, "text/event-stream");
        }
        if let Some(api_key) = &self.api_key {
            builder = builder.bearer_auth(api_key);
        }
        builder
    }
}

#[async_trait]
impl Provider for NvidiaProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn timeout_hint(&self) -> Option<Duration> {
        Some(self.timeout)
    }

    fn requires_key(&self) -> bool {
        self.requires_key
    }

    fn key_present(&self) -> bool {
        !self.requires_key
            || self
                .api_key
                .as_deref()
                .map(|value| !value.trim().is_empty())
                .unwrap_or(false)
    }

    async fn complete(&self, request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
        let response = self
            .request_builder(request, false)
            .send()
            .await
            .map_err(map_reqwest)?;
        let status = response.status();
        let headers = response.headers().clone();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(build_http_error(
                status.as_u16(),
                &headers,
                &text,
                self.api_key.as_deref(),
            ));
        }
        let text = response.text().await.map_err(map_reqwest)?;
        let value: Value = serde_json::from_str(&text).map_err(|error| {
            ProviderError::Protocol(format!("NVIDIA response is not valid JSON: {error}"))
        })?;
        let choice = value["choices"]
            .as_array()
            .and_then(|choices| choices.first())
            .ok_or_else(|| {
                ProviderError::Protocol("NVIDIA response has no choices array".to_string())
            })?;
        let message = &choice["message"];
        if !message.is_object() {
            return Err(ProviderError::Protocol(
                "NVIDIA response choice has no message object".to_string(),
            ));
        }
        let content = message["content"].as_str().unwrap_or("").to_string();
        let model = value["model"]
            .as_str()
            .filter(|value| !value.is_empty())
            .unwrap_or(&self.model)
            .to_string();
        let finish_reason = choice["finish_reason"]
            .as_str()
            .filter(|value| !value.is_empty())
            .unwrap_or("stop")
            .to_string();
        Ok(ChatResponse {
            content,
            model,
            finish_reason,
        })
    }

    async fn stream(&self, request: &ChatRequest) -> Result<ProviderStream, ProviderError> {
        let response = self
            .request_builder(request, true)
            .send()
            .await
            .map_err(map_reqwest)?;
        let status = response.status();
        let headers = response.headers().clone();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(build_http_error(
                status.as_u16(),
                &headers,
                &text,
                self.api_key.as_deref(),
            ));
        }

        let api_key = self.api_key.clone();
        let byte_stream = response.bytes_stream();
        let stream = async_stream::try_stream! {
            let mut byte_stream = Box::pin(byte_stream);
            let mut buffer = String::new();
            let mut finished = false;
            let mut completed = false;
            'outer: while let Some(chunk) = byte_stream.next().await {
                let bytes = chunk.map_err(map_reqwest)?;
                buffer.push_str(&String::from_utf8_lossy(&bytes));
                while let Some(position) = buffer.find('\n') {
                    let line = buffer[..position].trim_end_matches('\r').to_string();
                    buffer.drain(..=position);
                    completed |= reports_finish(&line);
                    match handle_sse_line(&line, api_key.as_deref())? {
                        SseLine::Content(content) => yield StreamChunk { content },
                        SseLine::Done => {
                            finished = true;
                            break 'outer;
                        }
                        SseLine::Skip => {}
                    }
                }
            }
            if !finished {
                let line = buffer.trim().to_string();
                completed |= line == "data: [DONE]" || reports_finish(&line);
                if !line.is_empty() {
                    if let SseLine::Content(content) =
                        handle_sse_line(&line, api_key.as_deref())?
                    {
                        yield StreamChunk { content };
                    }
                }
            }
            if !finished && !completed {
                Err(ProviderError::Protocol(
                    "NVIDIA stream ended before completion".to_string(),
                ))?;
            }
        };
        Ok(Box::pin(stream))
    }
}

#[derive(Debug)]
enum SseLine {
    Skip,
    Done,
    Content(String),
}

/// Whether the chunk says the model is done, with or without `[DONE]` after it.
fn reports_finish(line: &str) -> bool {
    line.trim()
        .strip_prefix("data:")
        .and_then(|data| serde_json::from_str::<Value>(data.trim()).ok())
        .is_some_and(|value| value["choices"][0]["finish_reason"].is_string())
}

fn handle_sse_line(line: &str, api_key: Option<&str>) -> Result<SseLine, ProviderError> {
    let line = line.trim();
    if line.is_empty() || line.starts_with(':') {
        return Ok(SseLine::Skip);
    }
    let Some(data) = line.strip_prefix("data:") else {
        return Ok(SseLine::Skip);
    };
    let data = data.trim();
    if data.is_empty() {
        return Ok(SseLine::Skip);
    }
    if data == "[DONE]" {
        return Ok(SseLine::Done);
    }
    let value: Value = serde_json::from_str(data).map_err(|_| {
        ProviderError::Protocol(format!(
            "NVIDIA stream sent invalid JSON: {}",
            truncate(&redact_secrets(data, api_key), 200)
        ))
    })?;
    if value.get("error").is_some() {
        let detail = redact_secrets(&error_detail_from_value(&value), api_key);
        return Err(ProviderError::Unavailable(format!(
            "NVIDIA stream error: {}",
            truncate(&detail, 300)
        )));
    }
    if let Some(content) = value["choices"][0]["delta"]["content"].as_str() {
        if !content.is_empty() {
            return Ok(SseLine::Content(content.to_string()));
        }
    }
    Ok(SseLine::Skip)
}

fn build_http_error(
    status: u16,
    headers: &HeaderMap,
    body: &str,
    api_key: Option<&str>,
) -> ProviderError {
    let kind = classify_status(status);
    let detail = redact_secrets(&error_detail(body), api_key);
    let mut parts = vec![kind.as_str().to_string()];
    if let Some(retry_after) = headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        parts.push(format!("retry_after={}", truncate(retry_after, 24)));
    }
    if let Some(request_id) = headers
        .get("nvcf-reqid")
        .and_then(|value| value.to_str().ok())
        .map(sanitize_header_value)
        .filter(|value| !value.is_empty())
    {
        parts.push(format!("request_id={request_id}"));
    }
    let prefix = parts.join("; ");
    let summary = if detail.is_empty() {
        prefix
    } else {
        format!("{prefix}: {}", truncate(&detail, 300))
    };
    ProviderError::Http {
        status,
        body: summary,
    }
}

fn error_detail(body: &str) -> String {
    match serde_json::from_str::<Value>(body) {
        Ok(value) => error_detail_from_value(&value),
        Err(_) => body.trim().to_string(),
    }
}

fn error_detail_from_value(value: &Value) -> String {
    let error = &value["error"];
    let message = error["message"]
        .as_str()
        .or_else(|| error.as_str())
        .or_else(|| value["detail"].as_str())
        .or_else(|| value["message"].as_str());
    let code = error["code"]
        .as_str()
        .or_else(|| error["type"].as_str());
    match (code, message) {
        (Some(code), Some(message)) => format!("{code}: {message}"),
        (None, Some(message)) => message.to_string(),
        (Some(code), None) => format!("error code {code}"),
        (None, None) => value.to_string(),
    }
}

/// Redact the configured key and any `nvapi-...` token from diagnostic text.
pub fn redact_secrets(text: &str, api_key: Option<&str>) -> String {
    let mut result = text.to_string();
    if let Some(key) = api_key {
        let key = key.trim();
        if !key.is_empty() {
            result = result.replace(key, "[redacted]");
        }
    }
    let mut out = String::with_capacity(result.len());
    let mut rest = result.as_str();
    while let Some(index) = rest.find("nvapi-") {
        out.push_str(&rest[..index]);
        out.push_str("[redacted]");
        let tail = &rest[index..];
        let end = tail
            .char_indices()
            .find(|(offset, ch)| {
                *offset > 0
                    && !(ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
            })
            .map(|(offset, _)| offset)
            .unwrap_or(tail.len());
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

fn sanitize_header_value(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | ':'))
        .take(64)
        .collect()
}

fn truncate(text: &str, limit: usize) -> String {
    let cleaned: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let mut out: String = cleaned.chars().take(limit).collect();
    if cleaned.chars().count() > limit {
        out.push('…');
    }
    out
}

fn map_reqwest(error: reqwest::Error) -> ProviderError {
    if error.is_timeout() {
        ProviderError::Timeout
    } else {
        ProviderError::Unavailable(format!(
            "NVIDIA transport error: {}",
            truncate(&error.to_string(), 200)
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_map_to_structured_error_kinds() {
        assert_eq!(classify_status(400), NvidiaErrorKind::InvalidRequest);
        assert_eq!(classify_status(401), NvidiaErrorKind::Authentication);
        assert_eq!(classify_status(403), NvidiaErrorKind::PermissionDenied);
        assert_eq!(classify_status(404), NvidiaErrorKind::ModelNotFound);
        assert_eq!(classify_status(429), NvidiaErrorKind::RateLimited);
        assert_eq!(classify_status(202), NvidiaErrorKind::Pending);
        assert_eq!(classify_status(502), NvidiaErrorKind::ServerError);
        assert_eq!(classify_status(418), NvidiaErrorKind::Http);
    }

    #[test]
    fn secrets_are_redacted_from_error_text() {
        let text = "invalid key nvapi-abc123_XYZ and configured-test-key";
        let redacted = redact_secrets(text, Some("configured-test-key"));
        assert!(!redacted.contains("nvapi-abc123_XYZ"));
        assert!(!redacted.contains("configured-test-key"));
        assert_eq!(redacted.matches("[redacted]").count(), 2);
    }

    #[test]
    fn http_error_contains_kind_retry_after_and_request_id_without_key() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, "17".parse().unwrap());
        headers.insert("nvcf-reqid", "req-123".parse().unwrap());
        let error = build_http_error(
            429,
            &headers,
            r#"{"error":{"message":"too many requests for nvapi-SECRET-1234","code":"rate_limit"}}"#,
            Some("nvapi-SECRET-1234"),
        );
        match error {
            ProviderError::Http { status, body } => {
                assert_eq!(status, 429);
                assert!(body.contains("rate_limited"));
                assert!(body.contains("retry_after=17"));
                assert!(body.contains("request_id=req-123"));
                assert!(body.contains("rate_limit"));
                assert!(!body.contains("nvapi-SECRET-1234"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn sse_lines_ignore_reasoning_and_surface_errors() {
        let done = handle_sse_line("data: [DONE]", None).unwrap();
        assert!(matches!(done, SseLine::Done));
        let content = handle_sse_line(
            r#"data: {"choices":[{"delta":{"content":"ok"}}]}"#,
            None,
        )
        .unwrap();
        assert!(matches!(content, SseLine::Content(value) if value == "ok"));
        let reasoning = handle_sse_line(
            r#"data: {"choices":[{"delta":{"reasoning_content":"hidden"}}]}"#,
            None,
        )
        .unwrap();
        assert!(matches!(reasoning, SseLine::Skip));
        let error = handle_sse_line(
            r#"data: {"error":{"message":"bad nvapi-LEAK-999","code":"upstream_error"}}"#,
            None,
        )
        .unwrap_err();
        assert!(!error.to_string().contains("nvapi-LEAK-999"));
        assert!(error.to_string().contains("NVIDIA stream error"));
    }
}
