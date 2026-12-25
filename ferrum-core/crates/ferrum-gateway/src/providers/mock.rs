//! Deterministic provider for tests and the offline demo.

use std::time::Duration;

use async_trait::async_trait;
use futures_util::stream;

use crate::{
    error::ProviderError,
    provider::{Provider, ProviderStream},
    types::{ChatRequest, ChatResponse, StreamChunk},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MockBehavior {
    Success,
    Error,
    Timeout,
}

impl MockBehavior {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "success" | "ok" => Some(Self::Success),
            "error" | "fail" => Some(Self::Error),
            "timeout" => Some(Self::Timeout),
            _ => None,
        }
    }
}

pub struct MockProvider {
    name: String,
    model: String,
    behavior: MockBehavior,
    delay: Duration,
    timeout_hint: Option<Duration>,
}

impl MockProvider {
    pub fn new(
        name: String,
        model: String,
        behavior: MockBehavior,
        delay: Duration,
    ) -> Self {
        Self {
            name,
            model,
            behavior,
            delay,
            timeout_hint: None,
        }
    }

    pub fn with_timeout_hint(mut self, timeout_hint: Option<Duration>) -> Self {
        self.timeout_hint = timeout_hint;
        self
    }

    fn answer(request: &ChatRequest) -> String {
        let last = request.last_user_content();
        if last.is_empty() {
            "FERRUM mock: (empty)".to_string()
        } else {
            format!("FERRUM mock: {last}")
        }
    }
}

#[async_trait]
impl Provider for MockProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn timeout_hint(&self) -> Option<Duration> {
        self.timeout_hint
    }

    async fn complete(&self, request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        match self.behavior {
            MockBehavior::Success => Ok(ChatResponse {
                content: Self::answer(request),
                model: self.model.clone(),
                finish_reason: "stop".to_string(),
            }),
            MockBehavior::Error => Err(ProviderError::Unavailable(
                "mock provider configured to fail".to_string(),
            )),
            MockBehavior::Timeout => Err(ProviderError::Timeout),
        }
    }

    async fn stream(&self, request: &ChatRequest) -> Result<ProviderStream, ProviderError> {
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        match self.behavior {
            MockBehavior::Success => {
                let answer = Self::answer(request);
                let chunks = vec![
                    "FERRUM".to_string(),
                    " mock".to_string(),
                    ": ".to_string(),
                    answer
                        .strip_prefix("FERRUM mock: ")
                        .unwrap_or(&answer)
                        .to_string(),
                ];
                Ok(Box::pin(stream::iter(chunks.into_iter().map(|content| {
                    Ok(StreamChunk { content })
                }))))
            }
            MockBehavior::Error => Err(ProviderError::Unavailable(
                "mock provider configured to fail".to_string(),
            )),
            MockBehavior::Timeout => Err(ProviderError::Timeout),
        }
    }
}
