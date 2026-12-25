//! Controlled Windows UI Automation action executor.
//!
//! Sequence for every request:
//! 1. cancellation check and request/policy precheck (fail-closed),
//! 2. semantic pre-snapshot of the target window,
//! 3. fresh reference resolution (`UiRef` revalidation),
//! 4. target-state precheck (password/disabled/offscreen/dry-run/confirmation),
//! 5. user-priority baseline and final cancellation/user-input check,
//! 6. single UIA pattern call (`Invoke` or `Value.SetValue`),
//! 7. post-action verification with bounded polling.

use std::time::{Duration, Instant};

use crate::action::{
    element_identity, now_unix_ms, precheck, precheck_request, verify_invoke_elements,
    verify_set_value, ActionKind, ActionPolicy, ActionRequest, ActionResult, BlockReason,
    CancelToken, Gate, Verification, SCHEMA_ACTION_RESULT,
};
use crate::contract::PerceptionPolicy;
use crate::diff::semantic_digest;
use crate::platform::win::input::last_input_tick;
use crate::platform::win::uia::UiaSession;

const VERIFY_TIMEOUT: Duration = Duration::from_millis(1200);
const VERIFY_POLL: Duration = Duration::from_millis(60);

fn semantic_policy() -> PerceptionPolicy {
    PerceptionPolicy {
        max_elements: 600,
        max_depth: 16,
        include_offscreen: false,
        redact_passwords: true,
        capture: Default::default(),
    }
}

/// Execute (or dry-run) one action. `input_tick` is injectable for tests.
pub fn execute_action(
    session: &UiaSession,
    request: &ActionRequest,
    policy: &ActionPolicy,
    cancel: &CancelToken,
    input_tick: &dyn Fn() -> u32,
) -> ActionResult {
    let started = Instant::now();
    let elapsed = || started.elapsed().as_millis() as u64;

    if cancel.is_cancelled() {
        return ActionResult::blocked(
            request,
            BlockReason::Cancelled,
            elapsed(),
            false,
            Some(request.target.clone()),
        );
    }
    if let Err(reason) = precheck_request(request, policy) {
        return ActionResult::blocked(
            request,
            reason,
            elapsed(),
            false,
            Some(request.target.clone()),
        );
    }

    // Pre-state semantic snapshot for post-action verification.
    let (_, _, pre_elements, _) = session.snapshot_window(request.target.window_hwnd, &semantic_policy());
    let pre_digest = semantic_digest(None, &pre_elements);

    // Fresh reference resolution: revalidates window, runtime id, identity and state.
    let (element, meta) = match session.resolve_target(&request.target) {
        Ok(found) => found,
        Err(err) => {
            return ActionResult::blocked(
                request,
                err.into(),
                elapsed(),
                false,
                Some(request.target.clone()),
            );
        }
    };

    let gate = match precheck(request, &meta, policy) {
        Ok(gate) => gate,
        Err(reason) => {
            let mut blocked = ActionResult::blocked(
                request,
                reason,
                elapsed(),
                false,
                Some(request.target.clone()),
            );
            blocked.pre_digest = Some(pre_digest);
            return blocked;
        }
    };

    if gate == Gate::DryRun {
        return ActionResult {
            schema: SCHEMA_ACTION_RESULT.to_string(),
            request_id: request.request_id.clone(),
            action: request.action,
            status: "dry_run".to_string(),
            dry_run: true,
            confirmed: request.confirmed,
            block_reason: None,
            target: Some(request.target.clone()),
            window_title: None,
            pre_digest: Some(pre_digest.clone()),
            post_digest: Some(pre_digest.clone()),
            detail: Some("target validated; action not executed".into()),
            verification: Verification::not_attempted("dry run"),
            elapsed_ms: elapsed(),
            user_priority: false,
            captured_at_unix_ms: now_unix_ms(),
        };
    }

    // User priority: any physical input after this baseline aborts execution.
    let baseline_tick = input_tick();
    if cancel.is_cancelled() {
        return ActionResult::blocked(
            request,
            BlockReason::Cancelled,
            elapsed(),
            false,
            Some(request.target.clone()),
        );
    }
    if input_tick() != baseline_tick {
        return ActionResult::blocked(
            request,
            BlockReason::UserTookOver,
            elapsed(),
            true,
            Some(request.target.clone()),
        );
    }

    let execution = match request.action {
        ActionKind::Invoke => session.invoke_element(&element),
        ActionKind::SetValue => {
            session.set_value_element(&element, request.value.as_deref().unwrap_or(""))
        }
    };
    if let Err(message) = execution {
        let reason = if message.starts_with("pattern_unavailable") {
            BlockReason::PatternUnavailable
        } else {
            BlockReason::ExecutionFailed
        };
        let mut result = ActionResult::blocked(
            request,
            reason.clone(),
            elapsed(),
            false,
            Some(request.target.clone()),
        );
        result.status = "failed".to_string();
        result.pre_digest = Some(pre_digest);
        result.detail = Some(message);
        return result;
    }

    // Post-action verification with bounded polling.
    // Invoke uses element-level semantic content diffs (not the whole-window
    // digest), so relayout or a focus change alone is not counted as an effect.
    let (verification, post_digest) = match request.action {
        ActionKind::Invoke => {
            let target_identity = element_identity(&meta);
            let deadline = Instant::now() + VERIFY_TIMEOUT;
            loop {
                std::thread::sleep(VERIFY_POLL);
                let (_, _, post_elements, _) =
                    session.snapshot_window(request.target.window_hwnd, &semantic_policy());
                let digest = semantic_digest(None, &post_elements);
                let post_name = match session.resolve_target(&request.target) {
                    Ok((_, post_meta)) => post_meta.name,
                    Err(_) => String::new(),
                };
                let verification = verify_invoke_elements(
                    &pre_elements,
                    &post_elements,
                    &target_identity,
                    &meta.name,
                    &post_name,
                );
                if verification.verified || Instant::now() >= deadline {
                    break (verification, Some(digest));
                }
            }
        }
        ActionKind::SetValue => {
            std::thread::sleep(VERIFY_POLL);
            let expected = request.value.as_deref().unwrap_or("");
            let readback = match session.resolve_target(&request.target) {
                Ok((post_element, _)) => session.read_value_element(&post_element).ok(),
                Err(_) => None,
            };
            let verification = verify_set_value(expected, readback.as_deref());
            let (_, _, post_elements, _) =
                session.snapshot_window(request.target.window_hwnd, &semantic_policy());
            let digest = semantic_digest(None, &post_elements);
            (verification, Some(digest))
        }
    };

    let status = if verification.verified {
        "executed"
    } else {
        "failed"
    };
    ActionResult {
        schema: SCHEMA_ACTION_RESULT.to_string(),
        request_id: request.request_id.clone(),
        action: request.action,
        status: status.to_string(),
        dry_run: false,
        confirmed: request.confirmed,
        block_reason: if verification.verified {
            None
        } else {
            Some(BlockReason::VerificationFailed.code().to_string())
        },
        target: Some(request.target.clone()),
        window_title: None,
        pre_digest: Some(pre_digest),
        post_digest,
        detail: None,
        verification,
        elapsed_ms: elapsed(),
        user_priority: false,
        captured_at_unix_ms: now_unix_ms(),
    }
}

/// Convenience wrapper using the real physical-input tick.
pub fn execute_action_default(
    session: &UiaSession,
    request: &ActionRequest,
    policy: &ActionPolicy,
    cancel: &CancelToken,
) -> ActionResult {
    execute_action(session, request, policy, cancel, &last_input_tick)
}
