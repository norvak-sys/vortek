use serde::{Deserialize, Serialize};
use std::fmt;

/// Error shape shared by the pipeline, HTTP API and SSE events.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VoiceError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
}

impl VoiceError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable: false,
        }
    }

    pub fn retryable(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable: true,
        }
    }

    pub fn config(message: impl Into<String>) -> Self {
        Self::new("invalid_config", message)
    }

    pub fn offline(message: impl Into<String>) -> Self {
        Self::new("offline", message)
    }

    pub fn cancelled() -> Self {
        Self::new("cancelled", "Vorgang abgebrochen")
    }

    pub fn provider(op: &str, message: impl Into<String>) -> Self {
        Self::retryable(format!("{op}_failed"), message)
    }
}

impl fmt::Display for VoiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for VoiceError {}

pub type VoiceResult<T> = Result<T, VoiceError>;
