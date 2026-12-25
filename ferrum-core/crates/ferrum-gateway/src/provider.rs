//! Provider abstraction. The gateway owns fallback and timeouts; providers
//! only speak to one upstream.

use std::{pin::Pin, time::Duration};

use async_trait::async_trait;
use futures_util::Stream;

use crate::{
    error::ProviderError,
    types::{ChatRequest, ChatResponse, StreamChunk},
};

pub type ProviderStream =
    Pin<Box<dyn Stream<Item = Result<StreamChunk, ProviderError>> + Send>>;

#[async_trait]
pub trait Provider: Send + Sync {
    fn name(&self) -> &str;
    fn model(&self) -> &str;
    /// Optional per-provider timeout. The gateway uses the smaller of this
    /// hint and its global request timeout.
    fn timeout_hint(&self) -> Option<Duration> {
        None
    }
    /// True when the provider requires a configured API key.
    fn requires_key(&self) -> bool {
        false
    }
    /// False when a required key is missing; the gateway skips such providers.
    fn key_present(&self) -> bool {
        true
    }
    async fn complete(&self, request: &ChatRequest) -> Result<ChatResponse, ProviderError>;
    async fn stream(&self, request: &ChatRequest) -> Result<ProviderStream, ProviderError>;
}
