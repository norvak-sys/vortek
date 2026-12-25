//! Interface prepared for a later local vision stage.
//!
//! RTDI-02 never captures a frame for vision. A request exists only when the
//! snapshot policy explicitly enabled capture, and it never permits persistence.

use serde::{Deserialize, Serialize};

use crate::contract::{PerceptionSnapshot, Rect};

pub const SCHEMA_VISION_REQUEST: &str = "vortek.rtdi.vision-request.v1";

/// Region-of-interest request for a future vision module. No pixels are carried.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisionRequest {
    pub schema: String,
    pub window_hwnd: u64,
    pub pid: u32,
    pub process_name: Option<String>,
    pub region: Option<Rect>,
    pub reason: String,
    pub capture_opt_in: bool,
    pub persistence: bool,
    pub frame_digest: Option<String>,
}

/// Build a vision request from an opt-in snapshot. Returns `None` when capture
/// is not explicitly enabled or there is no foreground window.
pub fn build_vision_request(snapshot: &PerceptionSnapshot, reason: &str) -> Option<VisionRequest> {
    if !snapshot.policy.capture.enabled || snapshot.policy.capture.persist_frames {
        return None;
    }
    let foreground = snapshot.foreground.as_ref()?;
    Some(VisionRequest {
        schema: SCHEMA_VISION_REQUEST.to_string(),
        window_hwnd: foreground.hwnd,
        pid: foreground.pid,
        process_name: foreground.process_name.clone(),
        region: foreground.bounds,
        reason: reason.to_string(),
        capture_opt_in: true,
        persistence: false,
        frame_digest: snapshot.capture.as_ref().map(|c| c.frame_digest.clone()),
    })
}
