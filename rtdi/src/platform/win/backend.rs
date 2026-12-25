//! Windows backend for the loopback JSONL adapter.
//!
//! Uses the same UIA snapshot, context builder and controlled action executor
//! as the CLI. Context is always built with `local_only = true` and without
//! capture.

use std::time::Instant;

use crate::action::{ActionPolicy, ActionRequest, ActionResult, BlockReason, CancelToken};
use crate::adapter::{AdapterBackend, ReferenceCheck};
use crate::reference::UiRef;
use crate::context::{build_context, ContextPolicy, DesktopContext, MAX_BUDGET_ELEMENTS};
use crate::contract::{PerceptionPolicy, PerceptionSnapshot, SCHEMA_SNAPSHOT};
use crate::monitors::{monitor_for_rect, validate_monitors};
use crate::platform::win::action::execute_action_default;
use crate::platform::win::monitors::{list_monitors, monitor_for_window};
use crate::platform::win::uia::UiaSession;

pub struct WinDesktopBackend {
    default_hwnd: Option<u64>,
}

impl WinDesktopBackend {
    /// `default_hwnd` is used when a request does not specify a window handle.
    pub fn new(default_hwnd: Option<u64>) -> Self {
        Self { default_hwnd }
    }
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl AdapterBackend for WinDesktopBackend {
    fn context(
        &self,
        hwnd: Option<u64>,
        budget_elements: u32,
        stale_after_ms: u64,
        seq: u64,
    ) -> Result<DesktopContext, String> {
        let session = UiaSession::new()?;
        let perception = PerceptionPolicy {
            max_elements: 300,
            max_depth: 12,
            include_offscreen: false,
            redact_passwords: true,
            capture: Default::default(),
        };
        let target_hwnd = hwnd.or(self.default_hwnd);
        let started = Instant::now();
        let (foreground, ui, elements, warnings) = match target_hwnd {
            Some(value) => session.snapshot_window(value, &perception),
            None => session.snapshot(&perception),
        };
        let mut snapshot = PerceptionSnapshot {
            schema: SCHEMA_SNAPSHOT.to_string(),
            seq,
            captured_at_unix_ms: now_unix_ms(),
            trigger: "adapter".to_string(),
            phase: "semantic".to_string(),
            elapsed_ms: started.elapsed().as_millis() as u64,
            policy: perception,
            foreground,
            ui,
            elements,
            capture: None,
            semantic_digest: String::new(),
            warnings,
            ready_for_vision: true,
        };
        snapshot.refresh_digest();
        if let Err(err) = snapshot.validate() {
            return Err(format!("snapshot_validation_failed: {err}"));
        }
        let monitors = list_monitors();
        let monitor = match &snapshot.foreground {
            Some(fg) => monitor_for_window(fg.hwnd)
                .or_else(|| fg.bounds.and_then(|b| monitor_for_rect(b, &monitors))),
            None => monitors.iter().find(|m| m.primary).cloned(),
        };
        let policy = ContextPolicy {
            budget_elements: budget_elements.clamp(1, MAX_BUDGET_ELEMENTS),
            stale_after_ms,
            local_only: true,
        };
        let mut context = build_context(
            &snapshot,
            monitors,
            monitor,
            &policy,
            now_unix_ms(),
            None,
        );
        if let Err(err) = validate_monitors(&context.monitors) {
            context
                .warnings
                .push(format!("monitor_topology_invalid: {err}"));
        }
        Ok(context)
    }

    fn resolve(&self, reference: &UiRef) -> Result<ReferenceCheck, String> {
        let session = UiaSession::new()?;
        match session.resolve_target(reference) {
            Ok(_) => Ok(ReferenceCheck::valid()),
            Err(err) => Ok(ReferenceCheck::invalid(err.code())),
        }
    }

    fn action(
        &self,
        request: &ActionRequest,
        policy: &ActionPolicy,
        cancel: &CancelToken,
    ) -> ActionResult {
        match UiaSession::new() {
            Ok(session) => execute_action_default(&session, request, policy, cancel),
            Err(_) => ActionResult::blocked(
                request,
                BlockReason::UiaUnavailable,
                0,
                false,
                Some(request.target.clone()),
            ),
        }
    }
}
