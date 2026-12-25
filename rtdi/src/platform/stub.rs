//! Non-Windows stub: the native backends are Windows-only by mission scope.

use crate::action::{ActionPolicy, ActionRequest, ActionResult, CancelToken};
use crate::context::MonitorInfo;
use crate::contract::{CaptureInfo, ForegroundWindow, PerceptionPolicy, ProcessMetrics, UiSummary};
use crate::reference::UiRef;

#[derive(Debug)]
pub struct PlatformError(pub String);

pub struct UiaSession;

impl UiaSession {
    pub fn new() -> Result<Self, PlatformError> {
        Err(PlatformError("RTDI requires Windows".into()))
    }
    pub fn snapshot(
        &self,
        _policy: &PerceptionPolicy,
    ) -> (Option<ForegroundWindow>, UiSummary, Vec<crate::contract::UiElement>, Vec<String>) {
        (
            None,
            UiSummary {
                element_count: 0,
                max_depth_reached: 0,
                truncated: false,
                password_elements: 0,
            },
            Vec::new(),
            vec!["unsupported_platform".into()],
        )
    }
    pub fn snapshot_window(
        &self,
        _hwnd: u64,
        _policy: &PerceptionPolicy,
    ) -> (Option<ForegroundWindow>, UiSummary, Vec<crate::contract::UiElement>, Vec<String>) {
        (None, UiSummary { element_count: 0, max_depth_reached: 0, truncated: false, password_elements: 0 }, Vec::new(), vec!["unsupported_platform".into()])
    }
    pub fn resolve_target(&self, _reference: &UiRef) -> Result<((), crate::contract::UiElement), crate::reference::RefError> {
        Err(crate::reference::RefError::UiaUnavailable)
    }
}

pub struct ForegroundWatcher;

impl ForegroundWatcher {
    pub fn new() -> Result<Self, PlatformError> {
        Err(PlatformError("RTDI requires Windows".into()))
    }
}

pub fn foreground_handle() -> u64 {
    0
}
pub fn foreground_window() -> Option<ForegroundWindow> {
    None
}
pub fn window_info(_hwnd: u64) -> Option<ForegroundWindow> {
    None
}
pub fn window_exists(_hwnd: u64) -> bool {
    false
}
pub fn find_visible_windows_for_pid(_pid: u32) -> Vec<u64> {
    Vec::new()
}
pub fn pump_foreground_events() -> u64 {
    0
}
pub fn take_foreground_event_count() -> u64 {
    0
}
pub fn wait_for_foreground_event(_timeout_ms: u64, _previous_count: u64) -> u64 {
    std::thread::sleep(std::time::Duration::from_millis(_timeout_ms.min(100)));
    0
}
pub fn capture_window_once(_hwnd: u64, _opt_in: bool) -> Result<CaptureInfo, PlatformError> {
    Err(PlatformError("RTDI requires Windows".into()))
}
pub fn process_metrics() -> ProcessMetrics {
    ProcessMetrics::default()
}
pub fn init_dpi_awareness() {}
pub fn list_monitors() -> Vec<MonitorInfo> {
    Vec::new()
}
pub fn monitor_for_window(_hwnd: u64) -> Option<MonitorInfo> {
    None
}
pub fn primary_monitor() -> Option<MonitorInfo> {
    None
}
pub fn last_input_tick() -> u32 {
    0
}
pub fn execute_action(
    _session: &UiaSession,
    request: &ActionRequest,
    _policy: &ActionPolicy,
    _cancel: &CancelToken,
    _input_tick: &dyn Fn() -> u32,
) -> ActionResult {
    ActionResult::blocked(
        request,
        crate::action::BlockReason::UiaUnavailable,
        0,
        false,
        Some(request.target.clone()),
    )
}
pub fn execute_action_default(
    session: &UiaSession,
    request: &ActionRequest,
    policy: &ActionPolicy,
    cancel: &CancelToken,
) -> ActionResult {
    execute_action(session, request, policy, cancel, &last_input_tick)
}
