//! Wire types for the small OpenAI-compatible surface.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatRequest {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub messages: Vec<Message>,
    #[serde(default)]
    pub stream: Option<bool>,
    #[serde(default)]
    pub temperature: Option<f32>,
    /// Explicit per-request data sharing consent for cloud providers. This is
    /// separate from the mode opt-in (`cloud_opt_in`) and defaults to false,
    /// so conversation context never reaches a cloud without explicit consent.
    #[serde(default)]
    pub allow_cloud_context: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub content: String,
}

impl ChatRequest {
    pub fn last_user_content(&self) -> &str {
        self.messages
            .iter()
            .rev()
            .find(|message| message.role.eq_ignore_ascii_case("user"))
            .map(|message| message.content.as_str())
            .unwrap_or("")
    }
}

#[derive(Debug, Clone)]
pub struct ChatResponse {
    pub content: String,
    pub model: String,
    pub finish_reason: String,
}

#[derive(Debug, Clone)]
pub struct StreamChunk {
    pub content: String,
}
