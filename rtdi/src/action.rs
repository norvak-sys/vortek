//! Controlled semantic UI actions: explicit policy, permission gate, dry-run,
//! confirmation, cancellation, user priority and post-action verification.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::contract::UiElement;
use crate::reference::UiRef;

pub const SCHEMA_ACTION_REQUEST: &str = "vortek.rtdi.action-request.v1";
pub const SCHEMA_ACTION_RESULT: &str = "vortek.rtdi.action-result.v1";
/// Hard upper bound for SetValue text length.
pub const MAX_VALUE_LEN: usize = 256;

/// Supported semantic actions. Nothing else can be requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    Invoke,
    SetValue,
}

impl ActionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ActionKind::Invoke => "invoke",
            ActionKind::SetValue => "set_value",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "invoke" | "click" => Some(ActionKind::Invoke),
            "set-value" | "set_value" | "setvalue" => Some(ActionKind::SetValue),
            _ => None,
        }
    }
}

/// Action request. `dry_run` only resolves and validates the target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionRequest {
    pub schema: String,
    pub request_id: String,
    pub target: UiRef,
    pub action: ActionKind,
    pub value: Option<String>,
    pub dry_run: bool,
    pub confirmed: bool,
    pub reason: Option<String>,
}

impl ActionRequest {
    pub fn new(target: UiRef, action: ActionKind, value: Option<String>, dry_run: bool, confirmed: bool) -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        Self {
            schema: SCHEMA_ACTION_REQUEST.to_string(),
            request_id: format!("act-{now:x}"),
            target,
            action,
            value,
            dry_run,
            confirmed,
            reason: None,
        }
    }
}

/// Permission policy. Deny by default: an empty process allowlist blocks all actions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionPolicy {
    pub allow_invoke: bool,
    pub allow_set_value: bool,
    pub require_confirmation: bool,
    pub allowed_processes: Vec<String>,
    pub max_value_len: usize,
}

impl Default for ActionPolicy {
    fn default() -> Self {
        Self {
            allow_invoke: true,
            allow_set_value: true,
            require_confirmation: true,
            allowed_processes: Vec::new(),
            max_value_len: MAX_VALUE_LEN,
        }
    }
}

impl ActionPolicy {
    pub fn allows_process(&self, process_name: Option<&str>) -> bool {
        let Some(name) = process_name else {
            return false;
        };
        self.allowed_processes
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(name))
    }
}

/// Gate result for a validated request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    DryRun,
    Execute,
}

/// Why a request was blocked or failed. Codes are stable for consumers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockReason {
    ProcessNotAllowed,
    ConfirmationRequired,
    ActionNotAllowed,
    InvalidRequest,
    Cancelled,
    UserTookOver,
    WindowGone,
    WindowChanged,
    ElementGone,
    ElementChanged,
    AmbiguousReference,
    SensitiveElement,
    ElementDisabled,
    ElementOffscreen,
    PatternUnavailable,
    ExecutionFailed,
    VerificationFailed,
    UiaUnavailable,
}

impl BlockReason {
    pub fn code(&self) -> &'static str {
        match self {
            BlockReason::ProcessNotAllowed => "process_not_allowed",
            BlockReason::ConfirmationRequired => "confirmation_required",
            BlockReason::ActionNotAllowed => "action_not_allowed",
            BlockReason::InvalidRequest => "invalid_request",
            BlockReason::Cancelled => "cancelled",
            BlockReason::UserTookOver => "user_took_over",
            BlockReason::WindowGone => "window_gone",
            BlockReason::WindowChanged => "window_changed",
            BlockReason::ElementGone => "element_gone",
            BlockReason::ElementChanged => "element_changed",
            BlockReason::AmbiguousReference => "ambiguous_reference",
            BlockReason::SensitiveElement => "sensitive_element",
            BlockReason::ElementDisabled => "element_disabled",
            BlockReason::ElementOffscreen => "element_offscreen",
            BlockReason::PatternUnavailable => "pattern_unavailable",
            BlockReason::ExecutionFailed => "execution_failed",
            BlockReason::VerificationFailed => "verification_failed",
            BlockReason::UiaUnavailable => "uia_unavailable",
        }
    }
}

impl std::fmt::Display for BlockReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl From<crate::reference::RefError> for BlockReason {
    fn from(value: crate::reference::RefError) -> Self {
        use crate::reference::RefError as R;
        match value {
            R::WindowChanged => BlockReason::WindowChanged,
            R::WindowGone => BlockReason::WindowGone,
            R::ElementGone => BlockReason::ElementGone,
            R::ElementChanged => BlockReason::ElementChanged,
            R::Ambiguous => BlockReason::AmbiguousReference,
            R::Disabled => BlockReason::ElementDisabled,
            R::Offscreen => BlockReason::ElementOffscreen,
            R::SensitiveElement => BlockReason::SensitiveElement,
            R::UiaUnavailable => BlockReason::UiaUnavailable,
        }
    }
}

/// Validate request shape and permissions independent of the target element.
pub fn precheck_request(
    request: &ActionRequest,
    policy: &ActionPolicy,
) -> Result<(), BlockReason> {
    if request.schema != SCHEMA_ACTION_REQUEST || request.request_id.is_empty() {
        return Err(BlockReason::InvalidRequest);
    }
    if !policy.allows_process(request.target.process_name.as_deref()) {
        return Err(BlockReason::ProcessNotAllowed);
    }
    match request.action {
        ActionKind::Invoke => {
            if !policy.allow_invoke || request.value.is_some() {
                return Err(if !policy.allow_invoke {
                    BlockReason::ActionNotAllowed
                } else {
                    BlockReason::InvalidRequest
                });
            }
        }
        ActionKind::SetValue => {
            if !policy.allow_set_value {
                return Err(BlockReason::ActionNotAllowed);
            }
            let Some(value) = request.value.as_deref() else {
                return Err(BlockReason::InvalidRequest);
            };
            if value.contains('\0') || value.len() > policy.max_value_len {
                return Err(BlockReason::InvalidRequest);
            }
        }
    }
    Ok(())
}

/// Validate target state, dry-run and confirmation for a resolved element.
pub fn precheck(
    request: &ActionRequest,
    target: &UiElement,
    policy: &ActionPolicy,
) -> Result<Gate, BlockReason> {
    precheck_request(request, policy)?;
    if target.is_password {
        return Err(BlockReason::SensitiveElement);
    }
    if !target.enabled {
        return Err(BlockReason::ElementDisabled);
    }
    if target.offscreen {
        return Err(BlockReason::ElementOffscreen);
    }
    if request.dry_run {
        return Ok(Gate::DryRun);
    }
    if policy.require_confirmation && !request.confirmed {
        return Err(BlockReason::ConfirmationRequired);
    }
    Ok(Gate::Execute)
}

/// Cooperative cancellation token (used by CLI and later runtime adapters).
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

/// Post-action verification result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verification {
    pub attempted: bool,
    pub verified: bool,
    pub change_detected: bool,
    pub detail: String,
    /// Non-password elements whose semantic content changed (precise evidence).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_elements: Vec<String>,
}

impl Verification {
    pub fn not_attempted(detail: &str) -> Self {
        Self {
            attempted: false,
            verified: false,
            change_detected: false,
            detail: detail.to_string(),
            changed_elements: Vec::new(),
        }
    }
}

/// Maximum number of element deltas kept in a verification result.
pub const MAX_CHANGED_ELEMENTS: usize = 8;

/// One semantic element change between pre- and post-action snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElementDelta {
    /// Stable identity (runtime id, or role + automation id + class name).
    pub identity: String,
    pub kind: &'static str,
    pub role: String,
    pub before: String,
    pub after: String,
}

impl ElementDelta {
    pub fn describe(&self) -> String {
        match self.kind {
            "added" => format!("{} '{}'", self.role, self.after),
            "removed" => format!("{} '{}'", self.role, self.before),
            _ => format!("{} '{}' -> '{}'", self.role, self.before, self.after),
        }
    }
}

/// Stable identity key of an element for post-action diffing. The name is not
/// part of the key, so a renamed control is still matched as the same element.
/// Password elements are never part of a verification diff.
pub fn element_identity(element: &UiElement) -> String {
    match &element.runtime_id {
        Some(id) => {
            let joined: Vec<String> = id.iter().map(|v| v.to_string()).collect();
            format!("rt:{}", joined.join("."))
        }
        None => format!(
            "id:{}|{}|{}",
            element.role,
            element.automation_id.clone().unwrap_or_default(),
            element.class_name.clone().unwrap_or_default()
        ),
    }
}

fn fnv_bytes(hash: &mut u64, data: &[u8]) {
    for b in data {
        *hash ^= u64::from(*b);
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

fn fnv_str(hash: &mut u64, value: &str) {
    fnv_bytes(hash, &(value.len() as u64).to_le_bytes());
    fnv_bytes(hash, value.as_bytes());
}

/// Semantic content fingerprint of one element. Layout position, tree index
/// and keyboard focus are excluded so relayout or a focus change alone is not
/// mistaken for an effect of the action.
fn content_fingerprint(element: &UiElement) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    fnv_bytes(&mut hash, b"vortek.rtdi.element.v1");
    fnv_bytes(&mut hash, &element.control_type.to_le_bytes());
    fnv_str(&mut hash, &element.role);
    fnv_str(&mut hash, &element.name);
    fnv_str(&mut hash, element.automation_id.as_deref().unwrap_or(""));
    fnv_bytes(&mut hash, &[u8::from(element.enabled), u8::from(element.offscreen)]);
    format!("{hash:016x}")
}

fn truncate_label(value: &str) -> String {
    const MAX: usize = 80;
    if value.chars().count() <= MAX {
        value.to_string()
    } else {
        let mut out: String = value.chars().take(MAX).collect();
        out.push('…');
        out
    }
}

fn element_map(elements: &[UiElement]) -> std::collections::BTreeMap<String, &UiElement> {
    let mut map = std::collections::BTreeMap::new();
    let mut seen: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    for element in elements {
        if element.is_password {
            continue;
        }
        let base = element_identity(element);
        let count = seen.entry(base.clone()).or_insert(0);
        let key = if *count == 0 {
            base
        } else {
            format!("{base}#{count}")
        };
        *count += 1;
        map.insert(key, element);
    }
    map
}

fn display_value(element: &UiElement) -> String {
    if !element.name.is_empty() {
        truncate_label(&element.name)
    } else if let Some(id) = &element.automation_id {
        format!("(id {})", truncate_label(id))
    } else {
        "(ohne Namen)".to_string()
    }
}

/// Element-level diff between the pre-action and post-action snapshot.
/// Only semantic content changes count: added, removed, renamed or
/// enabled-state changes of non-password elements.
pub fn diff_elements(before: &[UiElement], after: &[UiElement]) -> Vec<ElementDelta> {
    let before_map = element_map(before);
    let after_map = element_map(after);
    let mut deltas: Vec<ElementDelta> = Vec::new();
    for (key, old) in &before_map {
        match after_map.get(key) {
            None => deltas.push(ElementDelta {
                identity: key.clone(),
                kind: "removed",
                role: old.role.clone(),
                before: display_value(old),
                after: String::new(),
            }),
            Some(new) => {
                if content_fingerprint(old) != content_fingerprint(new) {
                    let (b, a) = if old.name != new.name {
                        (display_value(old), display_value(new))
                    } else {
                        (
                            format!("enabled={}", old.enabled),
                            format!("enabled={}", new.enabled),
                        )
                    };
                    deltas.push(ElementDelta {
                        identity: key.clone(),
                        kind: "changed",
                        role: new.role.clone(),
                        before: b,
                        after: a,
                    });
                }
            }
        }
    }
    for (key, new) in &after_map {
        if !before_map.contains_key(key) {
            deltas.push(ElementDelta {
                identity: key.clone(),
                kind: "added",
                role: new.role.clone(),
                before: String::new(),
                after: display_value(new),
            });
        }
    }
    deltas.truncate(MAX_CHANGED_ELEMENTS);
    deltas
}

/// Precise Invoke verification: compares element-level semantic content
/// instead of the whole-window digest. Verified when the target itself changed
/// or at least one non-password element changed, was added or was removed.
/// The result names the changed elements so a consumer can judge the effect.
pub fn verify_invoke_elements(
    before: &[UiElement],
    after: &[UiElement],
    target_identity: &str,
    before_target_name: &str,
    after_target_name: &str,
) -> Verification {
    let deltas = diff_elements(before, after);
    let target_renamed = before_target_name != after_target_name;
    let verified = target_renamed || !deltas.is_empty();
    if !verified {
        return Verification {
            attempted: true,
            verified: false,
            change_detected: false,
            detail: "no semantic element change detected after action".into(),
            changed_elements: Vec::new(),
        };
    }
    // Put the target's own delta first when present.
    let mut ordered: Vec<&ElementDelta> = Vec::new();
    for delta in &deltas {
        if delta.identity == target_identity {
            ordered.push(delta);
        }
    }
    for delta in &deltas {
        if delta.identity != target_identity {
            ordered.push(delta);
        }
    }
    let changed_elements: Vec<String> = ordered
        .iter()
        .take(MAX_CHANGED_ELEMENTS)
        .map(|d| d.describe())
        .collect();
    let detail = if !changed_elements.is_empty() {
        format!(
            "element semantic change detected ({}): {}",
            changed_elements.len(),
            changed_elements.join("; ")
        )
    } else {
        format!(
            "target name changed: '{}' -> '{}'",
            truncate_label(before_target_name),
            truncate_label(after_target_name)
        )
    };
    Verification {
        attempted: true,
        verified: true,
        change_detected: true,
        detail,
        changed_elements,
    }
}

/// Coarse Invoke verification based on the whole-window digest (kept for
/// callers without element lists; the action executor uses
/// [`verify_invoke_elements`]).
pub fn verify_invoke(
    before_window_digest: &str,
    after_window_digest: &str,
    before_target_name: &str,
    after_target_name: &str,
) -> Verification {
    let window_changed = before_window_digest != after_window_digest;
    let target_changed = before_target_name != after_target_name;
    let verified = window_changed || target_changed;
    let mut changed_elements = Vec::new();
    if target_changed {
        changed_elements.push(format!(
            "target: '{}' -> '{}'",
            truncate_label(before_target_name),
            truncate_label(after_target_name)
        ));
    }
    Verification {
        attempted: true,
        verified,
        change_detected: verified,
        detail: if verified {
            if target_changed {
                format!("target name changed: '{before_target_name}' -> '{after_target_name}'")
            } else {
                "window semantic digest changed".into()
            }
        } else {
            "no semantic change detected after action".into()
        },
        changed_elements,
    }
}

/// Verification for SetValue: read-back equals the requested value.
pub fn verify_set_value(expected: &str, readback: Option<&str>) -> Verification {
    match readback {
        Some(actual) if actual == expected => Verification {
            attempted: true,
            verified: true,
            change_detected: true,
            detail: "value read-back matches request".into(),
            changed_elements: Vec::new(),
        },
        Some(actual) => Verification {
            attempted: true,
            verified: false,
            change_detected: !actual.is_empty(),
            detail: format!("value read-back mismatch (len {})", actual.len()),
            changed_elements: Vec::new(),
        },
        None => Verification {
            attempted: true,
            verified: false,
            change_detected: false,
            detail: "value read-back unavailable".into(),
            changed_elements: Vec::new(),
        },
    }
}

/// Outcome of one controlled action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionResult {
    pub schema: String,
    pub request_id: String,
    pub action: ActionKind,
    /// `dry_run`, `executed`, `blocked`, `failed` or `cancelled`.
    pub status: String,
    pub dry_run: bool,
    pub confirmed: bool,
    pub block_reason: Option<String>,
    pub target: Option<UiRef>,
    pub window_title: Option<String>,
    pub pre_digest: Option<String>,
    pub post_digest: Option<String>,
    /// Optional human-readable detail (e.g. pattern or execution error).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub verification: Verification,
    pub elapsed_ms: u64,
    pub user_priority: bool,
    pub captured_at_unix_ms: u64,
}

impl ActionResult {
    pub fn blocked(
        request: &ActionRequest,
        reason: BlockReason,
        elapsed_ms: u64,
        user_priority: bool,
        target: Option<UiRef>,
    ) -> Self {
        Self {
            schema: SCHEMA_ACTION_RESULT.to_string(),
            request_id: request.request_id.clone(),
            action: request.action,
            status: if reason == BlockReason::Cancelled {
                "cancelled".to_string()
            } else {
                "blocked".to_string()
            },
            dry_run: request.dry_run,
            confirmed: request.confirmed,
            block_reason: Some(reason.code().to_string()),
            target,
            window_title: None,
            pre_digest: None,
            post_digest: None,
            detail: None,
            verification: Verification::not_attempted("action not executed"),
            elapsed_ms,
            user_priority,
            captured_at_unix_ms: now_unix_ms(),
        }
    }
}

pub fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
