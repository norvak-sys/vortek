//! FERRUM gateway skeleton.
//!
//! Security posture:
//! - bind is validated as exactly `127.0.0.1`;
//! - a bearer token is mandatory for every route;
//! - request bodies are capped before parsing;
//! - every provider attempt has a timeout;
//! - audit lines contain metadata only.

pub mod approval;
pub mod audit;
pub mod auth;
pub mod config;
pub mod contract;
pub mod error;
pub mod gateway;
pub mod jarvis;
pub mod jarvis_identity;
pub mod keys;
pub mod provider;
pub mod providers;
pub mod routing;
pub mod runtime;
pub mod types;
pub mod usage;
pub mod voice_routing;

pub use config::{Config, ProviderSpec};
pub use gateway::{build_router, build_router_with_jarvis};

#[cfg(test)]
mod test_alloc;
