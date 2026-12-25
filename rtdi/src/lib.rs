//! VORTEK RTDI-01 desktop perception foundation.
//!
//! Layering:
//! - [`policy`]: explicit, fail-closed perception and capture policy.
//! - [`contract`]: versioned JSON contracts for Cognitive Runtime, RD01 and vision.
//! - [`adaptive`]: event-driven, backoff-based sampling scheduler.
//! - [`diff`]: deterministic snapshot digest and change classification.
//! - [`platform`]: native Windows perception backends (UIA, WGC, foreground hook).
//!
//! No module stores screenshots, reads password values or performs input actions.

pub mod action;
pub mod adapter;
pub mod adaptive;
pub mod cognitive;
pub mod context;
pub mod contract;
pub mod diff;
pub mod hotkey;
pub mod monitors;
pub mod platform;
pub mod policy;
pub mod reference;
pub mod vision;

pub use action::{ActionKind, ActionPolicy, ActionRequest, ActionResult, CancelToken};
pub use adaptive::{AdaptiveScheduler, Trigger};
pub use cognitive::{AdapterResponse, ContextPacket, IsolatedCognitiveAdapter};
pub use context::{ContextPolicy, DesktopContext, MonitorInfo};
pub use contract::{
    CaptureInfo, CapturePolicy, ForegroundWindow, PerceptionPolicy, PerceptionSnapshot,
    ProcessMetrics, Rect, UiElement, UiSummary, SCHEMA_SNAPSHOT,
};
pub use policy::{PolicyError, PolicyLimits};
pub use reference::UiRef;
pub use vision::{build_vision_request, VisionRequest};
