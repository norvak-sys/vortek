//! Versioned contracts for desktop perception results (schema `vortek.rtdi.snapshot.v1`).
//!
//! Consumers: Cognitive Runtime (context enrichment), RD01 (resource/lifecycle mirror)
//! and future local vision inference. All fields are plain JSON data; there are no
//! image buffers and no input-action instructions in this contract.

use serde::{Deserialize, Serialize};

/// Wire schema for a single perception snapshot.
pub const SCHEMA_SNAPSHOT: &str = "vortek.rtdi.snapshot.v1";

/// Screen-space rectangle in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(&self) -> i32 {
        (self.right - self.left).max(0)
    }
    pub fn height(&self) -> i32 {
        (self.bottom - self.top).max(0)
    }
}

/// Explicit opt-in state for pixel capture. Capture is off unless the caller enables it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapturePolicy {
    /// Must be set explicitly (CLI flag `--allow-capture`) before a frame is requested.
    pub enabled: bool,
    /// RTDI-01 never persists frames. Must stay `false`; validation fails closed otherwise.
    pub persist_frames: bool,
}

impl Default for CapturePolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            persist_frames: false,
        }
    }
}

/// Limits and privacy switches for semantic UI perception.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerceptionPolicy {
    /// Hard cap of emitted UI elements per snapshot (bounds worst-case UIA latency).
    pub max_elements: u32,
    /// Hard cap of tree depth per snapshot.
    pub max_depth: u8,
    /// Include elements marked off-screen by UIA.
    pub include_offscreen: bool,
    /// Mask names of password controls. Must stay `true`; validation fails closed otherwise.
    pub redact_passwords: bool,
    /// Per-pixel capture policy; disabled by default.
    pub capture: CapturePolicy,
}

impl Default for PerceptionPolicy {
    fn default() -> Self {
        Self {
            max_elements: 300,
            max_depth: 12,
            include_offscreen: false,
            redact_passwords: true,
            capture: CapturePolicy::default(),
        }
    }
}

/// Active foreground window with its process attribution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForegroundWindow {
    /// Native window handle value (decimal string; stable only for the window lifetime).
    pub hwnd: u64,
    pub title: String,
    pub class_name: Option<String>,
    pub pid: u32,
    pub process_name: Option<String>,
    pub bounds: Option<Rect>,
    pub visible: bool,
}

/// One semantic UI element from the UI Automation control view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiElement {
    /// Pre-order index within this snapshot.
    pub index: u32,
    pub depth: u8,
    /// UIA control type id (e.g. 50000 = Button).
    pub control_type: u32,
    /// Human-readable role derived from the control type id.
    pub role: String,
    /// Accessible name, or `<redacted>` for password controls.
    pub name: String,
    pub automation_id: Option<String>,
    pub class_name: Option<String>,
    pub bounds: Option<Rect>,
    pub enabled: bool,
    pub offscreen: bool,
    pub is_password: bool,
    /// UI Automation runtime id (additive, optional; used by stable target references).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<Vec<i32>>,
    /// Whether the element currently has keyboard focus (additive, optional).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_focus: bool,
}

/// Summary of the semantic tree capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiSummary {
    pub element_count: u32,
    pub max_depth_reached: u8,
    /// True if the element or depth cap cut the tree.
    pub truncated: bool,
    pub password_elements: u32,
}

/// Optional pixel-capture metadata. The frame itself is never kept or serialized.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureInfo {
    pub backend: String,
    pub width: u32,
    pub height: u32,
    /// Time from pool creation to first frame in milliseconds.
    pub first_frame_ms: u64,
    /// FNV-1a 64 digest over the BGRA pixels of the single captured frame.
    pub frame_digest: String,
    pub mean_luma: u8,
    pub persisted: bool,
}

/// Self-measurement of the probe process (no GPU values; GPU is not loaded by RTDI-01).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessMetrics {
    pub cpu_user_ms: u64,
    pub cpu_kernel_ms: u64,
    pub working_set_kb: u64,
    pub private_kb: u64,
}

/// Structured result of one perception step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerceptionSnapshot {
    pub schema: String,
    /// Monotonic snapshot counter within one probe session.
    pub seq: u64,
    /// Unix time in milliseconds (UTC).
    pub captured_at_unix_ms: u64,
    /// Why the snapshot was taken: startup, foreground_change, manual or idle_verify.
    pub trigger: String,
    /// Semantic phase: `semantic` always; `semantic+pixel` only with explicit capture opt-in.
    pub phase: String,
    pub elapsed_ms: u64,
    pub policy: PerceptionPolicy,
    pub foreground: Option<ForegroundWindow>,
    pub ui: UiSummary,
    pub elements: Vec<UiElement>,
    pub capture: Option<CaptureInfo>,
    /// Stable digest of foreground + elements; equal digests mean no visible semantic change.
    pub semantic_digest: String,
    /// Errors collected without aborting the snapshot (e.g. UIA unavailable for one window).
    pub warnings: Vec<String>,
    /// True if the snapshot is usable as input for later vision/cognitive stages.
    pub ready_for_vision: bool,
}

impl PerceptionSnapshot {
    /// Recompute the semantic digest from the current foreground and elements.
    pub fn refresh_digest(&mut self) {
        self.semantic_digest = crate::diff::semantic_digest(self.foreground.as_ref(), &self.elements);
    }

    /// Validate schema and fail-closed invariants before handing data to consumers.
    pub fn validate(&self) -> Result<(), String> {
        if self.schema != SCHEMA_SNAPSHOT {
            return Err(format!("unsupported schema: {}", self.schema));
        }
        if self.policy.capture.persist_frames {
            return Err("persist_frames must be false".into());
        }
        if !self.policy.redact_passwords {
            return Err("redact_passwords must be true".into());
        }
        for element in &self.elements {
            if element.is_password && element.name != crate::policy::REDACTED {
                return Err(format!("password element {} is not redacted", element.index));
            }
        }
        if let Some(capture) = &self.capture {
            if capture.persisted {
                return Err("captured frames must not be persisted".into());
            }
            if !self.policy.capture.enabled {
                return Err("capture info present without explicit opt-in".into());
            }
        }
        Ok(())
    }
}
