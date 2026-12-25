//! OpenAI-compatible upstream adapter. It never logs request or response
//! bodies; errors are truncated to a short diagnostic.

use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{json, Value};

use crate::{
    error::ProviderError,
    provider::{Provider, ProviderStream},
    types::{ChatRequest, ChatResponse, StreamChunk},
};

pub struct OpenAiCompatProvider {
    name: String,
    base_url: String,
    model: String,
    api_key: Option<String>,
    requires_key: bool,
    client: reqwest::Client,
}

impl OpenAiCompatProvider {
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
            .map_err(|error| ProviderError::Unavailable(error.to_string()))?;
        Ok(Self {
            name,
            base_url: base_url.trim_end_matches('/').to_string(),
            model,
            api_key,
            requires_key: false,
            client,
        })
    }

    /// Mark whether a missing key should disable this provider.
    pub fn with_requires_key(mut self, requires_key: bool) -> Self {
        self.requires_key = requires_key;
        self
    }

    fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.base_url)
    }

    fn request_builder(&self, request: &ChatRequest, stream: bool) -> reqwest::RequestBuilder {
        let mut builder = self.client.post(self.endpoint()).json(&json!({
            "model": self.model,
            "messages": request.messages,
            "stream": stream,
        }));
        if let Some(api_key) = &self.api_key {
            builder = builder.bearer_auth(api_key);
        }
        builder
    }
}

#[async_trait]
impl Provider for OpenAiCompatProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn requires_key(&self) -> bool {
        self.requires_key
    }

    fn key_present(&self) -> bool {
        !self.requires_key || self.api_key.is_some()
    }

    async fn complete(&self, request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
        let response = self
            .request_builder(request, false)
            .send()
            .await
            .map_err(map_reqwest)?;
        let status = response.status();
        let text = response.text().await.map_err(map_reqwest)?;
        if !status.is_success() {
            return Err(ProviderError::Http {
                status: status.as_u16(),
                body: truncate(&text, 300),
            });
        }
        let value: Value = serde_json::from_str(&text)
            .map_err(|error| ProviderError::Protocol(error.to_string()))?;
        let content = value["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let model = value["model"]
            .as_str()
            .unwrap_or(&self.model)
            .to_string();
        let finish_reason = value["choices"][0]["finish_reason"]
            .as_str()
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
        if !status.is_success() {
            let text = response.text().await.map_err(map_reqwest)?;
            return Err(ProviderError::Http {
                status: status.as_u16(),
                body: truncate(&text, 300),
            });
        }

        let byte_stream = response.bytes_stream();
        let stream = async_stream::try_stream! {
            let mut byte_stream = Box::pin(byte_stream);
            let mut buffer = String::new();
            let mut completed = false;
            while let Some(chunk) = byte_stream.next().await {
                let bytes = chunk.map_err(|error| ProviderError::Unavailable(error.to_string()))?;
                buffer.push_str(&String::from_utf8_lossy(&bytes));
                while let Some(position) = buffer.find('\n') {
                    let line = buffer[..position].trim_end_matches('\r').to_string();
                    buffer.drain(..=position);
                    let Some(data) = line.strip_prefix("data:") else {
                        continue;
                    };
                    let data = data.trim();
                    if data == "[DONE]" {
                        return;
                    }
                    let Ok(value) = serde_json::from_str::<Value>(data) else {
                        continue;
                    };
                    completed |= value["choices"][0]["finish_reason"].is_string();
                    if let Some(content) = value["choices"][0]["delta"]["content"].as_str() {
                        if !content.is_empty() {
                            yield StreamChunk {
                                content: content.to_string(),
                            };
                        }
                    }
                }
            }
            // `[DONE]` returns above; without it only a finish_reason proves the end.
            if !completed && buffer.trim() != "data: [DONE]" {
                Err(ProviderError::Unavailable(
                    "stream ended before completion".to_string(),
                ))?;
            }
        };
        Ok(Box::pin(stream))
    }
}

fn map_reqwest(error: reqwest::Error) -> ProviderError {
    if error.is_timeout() {
        ProviderError::Timeout
    } else {
        ProviderError::Unavailable(error.to_string())
    }
}

fn truncate(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}
