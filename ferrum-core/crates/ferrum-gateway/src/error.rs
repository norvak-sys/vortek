//! Error types. They never contain request payloads or credentials.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("bind address must be exactly 127.0.0.1, got {0:?}")]
    NonLoopback(String),
    #[error("gateway token is required; set the environment variable {0}")]
    MissingToken(String),
    #[error("invalid configuration: {0}")]
    Invalid(String),
    #[error("provider configuration failed: {0}")]
    Provider(String),
    #[error("could not read configuration: {0}")]
    Io(#[from] std::io::Error),
    #[error("could not parse TOML configuration: {0}")]
    Toml(#[from] toml::de::Error),
}

#[derive(Debug, Error, Clone)]
pub enum ProviderError {
    #[error("provider returned HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("provider request timed out")]
    Timeout,
    #[error("provider protocol error: {0}")]
    Protocol(String),
    #[error("provider unavailable: {0}")]
    Unavailable(String),
}
