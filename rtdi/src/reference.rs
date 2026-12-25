//! Stable target references for semantic UI elements and revalidation rules.
//!
//! A [`UiRef`] is captured from a snapshot element and later resolved against a
//! fresh UI Automation snapshot of the same window. Resolution fails closed when
//! the window changed, the element disappeared, its identity changed, or the
//! target is sensitive, disabled or off-screen.

use serde::{Deserialize, Serialize};

use crate::contract::{ForegroundWindow, UiElement};

/// Schema for a serialized target reference.
pub const SCHEMA_UI_REF: &str = "vortek.rtdi.ui-ref.v1";

/// Reason a reference could not be resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefError {
    WindowChanged,
    WindowGone,
    ElementGone,
    ElementChanged,
    Ambiguous,
    Disabled,
    Offscreen,
    SensitiveElement,
    UiaUnavailable,
}

impl RefError {
    pub fn code(&self) -> &'static str {
        match self {
            RefError::WindowChanged => "window_changed",
            RefError::WindowGone => "window_gone",
            RefError::ElementGone => "element_gone",
            RefError::ElementChanged => "element_changed",
            RefError::Ambiguous => "ambiguous_reference",
            RefError::Disabled => "element_disabled",
            RefError::Offscreen => "element_offscreen",
            RefError::SensitiveElement => "sensitive_element",
            RefError::UiaUnavailable => "uia_unavailable",
        }
    }
}

impl std::fmt::Display for RefError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for RefError {}

/// Stable target reference to one semantic UI element.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiRef {
    pub schema: String,
    pub window_hwnd: u64,
    pub pid: u32,
    pub process_name: Option<String>,
    /// UI Automation runtime id; stable for the lifetime of the UI element.
    pub runtime_id: Option<Vec<i32>>,
    pub control_type: u32,
    pub role: String,
    pub automation_id: Option<String>,
    pub name: String,
}

impl UiRef {
    pub fn from_element(window: &ForegroundWindow, element: &UiElement) -> Self {
        Self {
            schema: SCHEMA_UI_REF.to_string(),
            window_hwnd: window.hwnd,
            pid: window.pid,
            process_name: window.process_name.clone(),
            runtime_id: element.runtime_id.clone(),
            control_type: element.control_type,
            role: element.role.clone(),
            automation_id: element.automation_id.clone(),
            name: element.name.clone(),
        }
    }

    /// Identity comparison used during revalidation (window is checked separately).
    pub fn matches_identity(&self, element: &UiElement) -> bool {
        self.role == element.role
            && self.automation_id == element.automation_id
            && self.name == element.name
            && self.runtime_id.is_some()
            && self.runtime_id == element.runtime_id
    }
}

/// Resolve `reference` in a fresh element list of `window_hwnd`.
///
/// Returns the element index. Checks, in order: window identity, unique match,
/// identity match, sensitive flag, enabled and off-screen state.
pub fn resolve_reference(
    window_hwnd: u64,
    reference: &UiRef,
    fresh: &[UiElement],
) -> Result<usize, RefError> {
    if window_hwnd == 0 || reference.window_hwnd == 0 {
        return Err(RefError::WindowGone);
    }
    if window_hwnd != reference.window_hwnd {
        return Err(RefError::WindowChanged);
    }

    let matches: Vec<usize> = match &reference.runtime_id {
        Some(runtime) => fresh
            .iter()
            .enumerate()
            .filter(|(_, e)| e.runtime_id.as_deref() == Some(runtime.as_slice()))
            .map(|(i, _)| i)
            .collect(),
        None => fresh
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                e.runtime_id.is_none()
                    && e.role == reference.role
                    && e.automation_id == reference.automation_id
                    && (reference.automation_id.is_some() || e.name == reference.name)
            })
            .map(|(i, _)| i)
            .collect(),
    };

    let index = match matches.as_slice() {
        [] => return Err(RefError::ElementGone),
        [only] => *only,
        _ => return Err(RefError::Ambiguous),
    };
    let element = &fresh[index];

    if reference.runtime_id.is_some() && !reference.matches_identity(element) {
        return Err(RefError::ElementChanged);
    }
    if reference.automation_id.is_none() && reference.runtime_id.is_none() && element.name != reference.name {
        return Err(RefError::ElementChanged);
    }
    if element.is_password {
        return Err(RefError::SensitiveElement);
    }
    if !element.enabled {
        return Err(RefError::Disabled);
    }
    if element.offscreen {
        return Err(RefError::Offscreen);
    }
    Ok(index)
}
