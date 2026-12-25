//! Microsoft UI Automation semantic perception and controlled pattern access.
//!
//! Read-only perception uses the Control View of a window, never reads value
//! patterns and masks password controls. Controlled actions use the same COM
//! session: a stable [`UiRef`] is resolved against a fresh tree walk and the
//! supported patterns (`Invoke`, `Value`) are applied only after the caller has
//! passed policy, confirmation and user-priority checks.

use std::ffi::c_void;

use windows::core::{Interface, BSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Ole::{
    SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetLBound, SafeArrayGetUBound,
    SafeArrayUnaccessData,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationInvokePattern,
    IUIAutomationTreeWalker, IUIAutomationValuePattern, UIA_CONTROLTYPE_ID, UIA_InvokePatternId,
    UIA_ValuePatternId,
};

use crate::contract::{ForegroundWindow, PerceptionPolicy, Rect, UiElement, UiSummary};
use crate::policy::sanitize_element;
use crate::platform::win::foreground::{foreground_window, window_exists, window_info};
use crate::reference::{resolve_reference, RefError, UiRef};

/// Map a UIA control type id to a stable role name.
pub fn role_name(control_type: u32) -> String {
    let role = match control_type {
        50000 => "Button",
        50001 => "Calendar",
        50002 => "CheckBox",
        50003 => "ComboBox",
        50004 => "Edit",
        50005 => "Hyperlink",
        50006 => "Image",
        50007 => "ListItem",
        50008 => "List",
        50009 => "Menu",
        50010 => "MenuBar",
        50011 => "MenuItem",
        50012 => "ProgressBar",
        50013 => "RadioButton",
        50014 => "ScrollBar",
        50015 => "Slider",
        50016 => "Spinner",
        50017 => "StatusBar",
        50018 => "Tab",
        50019 => "TabItem",
        50020 => "Text",
        50021 => "ToolBar",
        50022 => "ToolTip",
        50023 => "Tree",
        50024 => "TreeItem",
        50025 => "Custom",
        50026 => "Group",
        50027 => "Thumb",
        50028 => "DataGrid",
        50029 => "DataItem",
        50030 => "Document",
        50031 => "SplitButton",
        50032 => "Window",
        50033 => "Pane",
        50034 => "Header",
        50035 => "HeaderItem",
        50036 => "Table",
        50037 => "TitleBar",
        50038 => "Separator",
        50039 => "SemanticZoom",
        50040 => "AppBar",
        other => return format!("ControlType_{other}"),
    };
    role.to_string()
}

pub struct UiaSession {
    automation: IUIAutomation,
    com_initialized: bool,
}

impl UiaSession {
    pub fn new() -> Result<Self, String> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com_initialized = hr.is_ok();
        let automation: IUIAutomation = unsafe {
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("CoCreateInstance(CUIAutomation): {e}"))?
        };
        Ok(Self {
            automation,
            com_initialized,
        })
    }

    /// Snapshot the foreground window via UI Automation.
    pub fn snapshot(
        &self,
        policy: &PerceptionPolicy,
    ) -> (
        Option<ForegroundWindow>,
        UiSummary,
        Vec<UiElement>,
        Vec<String>,
    ) {
        let foreground = foreground_window();
        let Some(fg) = foreground.as_ref() else {
            return (
                None,
                empty_summary(),
                Vec::new(),
                vec!["no_foreground_window".into()],
            );
        };
        self.snapshot_window(fg.hwnd, policy)
    }

    /// Snapshot a specific window handle (semantic tree via Control View).
    pub fn snapshot_window(
        &self,
        hwnd_value: u64,
        policy: &PerceptionPolicy,
    ) -> (
        Option<ForegroundWindow>,
        UiSummary,
        Vec<UiElement>,
        Vec<String>,
    ) {
        let mut warnings = Vec::new();
        let mut summary = empty_summary();
        if hwnd_value == 0 {
            warnings.push("no_window".into());
            return (None, summary, Vec::new(), warnings);
        }
        if !window_exists(hwnd_value) {
            // Closed or invalid window handle: fail closed as no foreground
            // window instead of returning a stale window descriptor.
            warnings.push("window_gone".into());
            return (None, summary, Vec::new(), warnings);
        }
        let window = window_info_value(hwnd_value);
        let hwnd = HWND(hwnd_value as usize as *mut c_void);
        let root = match unsafe { self.automation.ElementFromHandle(hwnd) } {
            Ok(root) => root,
            Err(err) => {
                warnings.push(format!("uia_element_from_handle: {err}"));
                return (window, summary, Vec::new(), warnings);
            }
        };
        let walker = match unsafe { self.automation.ControlViewWalker() } {
            Ok(walker) => walker,
            Err(err) => {
                warnings.push(format!("uia_control_view_walker: {err}"));
                return (window, summary, Vec::new(), warnings);
            }
        };
        let elements = self.collect(&walker, &root, policy, &mut summary, &mut warnings);
        summary.element_count = elements.len() as u32;
        (window, summary, elements, warnings)
    }

    fn collect(
        &self,
        walker: &IUIAutomationTreeWalker,
        root: &IUIAutomationElement,
        policy: &PerceptionPolicy,
        summary: &mut UiSummary,
        warnings: &mut Vec<String>,
    ) -> Vec<UiElement> {
        let max_elements = policy.max_elements as usize;
        let max_depth = policy.max_depth;
        let mut elements: Vec<UiElement> = Vec::new();
        let mut stack: Vec<(IUIAutomationElement, u8)> = vec![(root.clone(), 0)];
        let mut visited_guard = 0usize;
        let visited_limit = max_elements.saturating_mul(20).max(2000);

        while let Some((element, depth)) = stack.pop() {
            if elements.len() >= max_elements {
                summary.truncated = true;
                break;
            }
            visited_guard += 1;
            if visited_guard > visited_limit {
                summary.truncated = true;
                warnings.push("uia_visited_guard".into());
                break;
            }

            match element_from_uia(&element, elements.len() as u32, depth, policy) {
                Some(el) => {
                    summary.max_depth_reached = summary.max_depth_reached.max(depth);
                    if el.is_password {
                        summary.password_elements = summary.password_elements.saturating_add(1);
                    }
                    elements.push(el);
                }
                None => continue,
            }

            if depth >= max_depth {
                if has_child(walker, &element) {
                    summary.truncated = true;
                }
                continue;
            }

            let mut children: Vec<IUIAutomationElement> = Vec::new();
            let mut child = get_first_child(walker, &element);
            while let Some(current) = child {
                children.push(current.clone());
                if children.len() >= max_elements + 1 {
                    summary.truncated = true;
                    break;
                }
                child = get_next_sibling(walker, &current);
            }
            for child in children.into_iter().rev() {
                stack.push((child, depth + 1));
            }
        }
        elements
    }

    /// Resolve a stable reference against a fresh tree walk of the target window.
    /// Returns the live UI Automation element and its fresh metadata.
    pub fn resolve_target(
        &self,
        reference: &UiRef,
    ) -> Result<(IUIAutomationElement, UiElement), RefError> {
        if reference.window_hwnd == 0 {
            return Err(RefError::WindowGone);
        }
        let hwnd = HWND(reference.window_hwnd as usize as *mut c_void);
        if unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(hwnd)) }.as_bool()
            == false
        {
            return Err(RefError::WindowGone);
        }
        let root = unsafe { self.automation.ElementFromHandle(hwnd) }
            .map_err(|_| RefError::UiaUnavailable)?;
        let walker = unsafe { self.automation.ControlViewWalker() }
            .map_err(|_| RefError::UiaUnavailable)?;
        let policy = PerceptionPolicy {
            max_elements: 2000,
            max_depth: 24,
            include_offscreen: true,
            redact_passwords: true,
            capture: Default::default(),
        };
        let mut summary = empty_summary();
        let mut warnings = Vec::new();
        // Walk and keep the live elements parallel to metadata so the target
        // can be resolved by the same rules as the pure reference module.
        let live = collect_live(&walker, &root, &policy, &mut summary, &mut warnings)
            .map_err(|_| RefError::UiaUnavailable)?;
        let meta: Vec<UiElement> = live.iter().map(|(_, m)| m.clone()).collect();
        let index = resolve_reference(reference.window_hwnd, reference, &meta)?;
        let (element, metadata) = live
            .into_iter()
            .nth(index)
            .ok_or(RefError::ElementGone)?;
        Ok((element, metadata))
    }

    /// Execute the UI Automation Invoke pattern on a resolved element.
    pub fn invoke_element(&self, element: &IUIAutomationElement) -> Result<(), String> {
        let pattern: IUIAutomationInvokePattern = unsafe {
            element
                .GetCurrentPatternAs(UIA_InvokePatternId)
                .map_err(|e| format!("pattern_unavailable: invoke ({e})"))?
        };
        unsafe { pattern.Invoke() }.map_err(|e| format!("invoke_failed: {e}"))
    }

    /// Execute the UI Automation Value pattern on a resolved element.
    /// The caller must have verified that the element is not a password field.
    pub fn set_value_element(&self, element: &IUIAutomationElement, value: &str) -> Result<(), String> {
        let pattern: IUIAutomationValuePattern = unsafe {
            element
                .GetCurrentPatternAs(UIA_ValuePatternId)
                .map_err(|e| format!("pattern_unavailable: value ({e})"))?
        };
        let bstr = BSTR::from(value);
        unsafe { pattern.SetValue(&bstr) }.map_err(|e| format!("set_value_failed: {e}"))
    }

    /// Read back the Value pattern of a resolved element.
    /// The caller must only use this for non-password elements.
    pub fn read_value_element(&self, element: &IUIAutomationElement) -> Result<String, String> {
        let pattern: IUIAutomationValuePattern = unsafe {
            element
                .GetCurrentPatternAs(UIA_ValuePatternId)
                .map_err(|e| format!("pattern_unavailable: value ({e})"))?
        };
        unsafe { pattern.CurrentValue() }
            .map(|b| b.to_string())
            .map_err(|e| format!("read_value_failed: {e}"))
    }
}

impl Drop for UiaSession {
    fn drop(&mut self) {
        if self.com_initialized {
            unsafe { CoUninitialize() };
        }
    }
}

fn empty_summary() -> UiSummary {
    UiSummary {
        element_count: 0,
        max_depth_reached: 0,
        truncated: false,
        password_elements: 0,
    }
}

fn window_info_value(hwnd_value: u64) -> Option<ForegroundWindow> {
    if hwnd_value == 0 {
        return None;
    }
    window_info(HWND(hwnd_value as usize as *mut c_void))
}

fn collect_live(
    walker: &IUIAutomationTreeWalker,
    root: &IUIAutomationElement,
    policy: &PerceptionPolicy,
    summary: &mut UiSummary,
    warnings: &mut Vec<String>,
) -> Result<Vec<(IUIAutomationElement, UiElement)>, ()> {
    let max_elements = policy.max_elements as usize;
    let max_depth = policy.max_depth;
    let mut out: Vec<(IUIAutomationElement, UiElement)> = Vec::new();
    let mut stack: Vec<(IUIAutomationElement, u8)> = vec![(root.clone(), 0)];
    let mut visited = 0usize;
    let limit = max_elements.saturating_mul(20).max(2000);
    while let Some((element, depth)) = stack.pop() {
        if out.len() >= max_elements {
            summary.truncated = true;
            break;
        }
        visited += 1;
        if visited > limit {
            summary.truncated = true;
            warnings.push("uia_visited_guard".into());
            break;
        }
        if let Some(meta) = element_from_uia(&element, out.len() as u32, depth, policy) {
            summary.max_depth_reached = summary.max_depth_reached.max(depth);
            if meta.is_password {
                summary.password_elements += 1;
            }
            out.push((element.clone(), meta));
        }
        if depth >= max_depth {
            if has_child(walker, &element) {
                summary.truncated = true;
            }
            continue;
        }
        let mut children: Vec<IUIAutomationElement> = Vec::new();
        let mut child = get_first_child(walker, &element);
        while let Some(current) = child {
            children.push(current.clone());
            if children.len() >= max_elements + 1 {
                summary.truncated = true;
                break;
            }
            child = get_next_sibling(walker, &current);
        }
        for child in children.into_iter().rev() {
            stack.push((child, depth + 1));
        }
    }
    Ok(out)
}

fn get_first_child(
    walker: &IUIAutomationTreeWalker,
    element: &IUIAutomationElement,
) -> Option<IUIAutomationElement> {
    // S_FALSE / element-not-available is the normal end-of-children case.
    match unsafe { walker.GetFirstChildElement(element) } {
        Ok(child) if !child_is_null(&child) => Some(child),
        _ => None,
    }
}

fn get_next_sibling(
    walker: &IUIAutomationTreeWalker,
    element: &IUIAutomationElement,
) -> Option<IUIAutomationElement> {
    match unsafe { walker.GetNextSiblingElement(element) } {
        Ok(sibling) if !child_is_null(&sibling) => Some(sibling),
        _ => None,
    }
}

fn has_child(walker: &IUIAutomationTreeWalker, element: &IUIAutomationElement) -> bool {
    get_first_child(walker, element).is_some()
}

fn child_is_null(element: &IUIAutomationElement) -> bool {
    Interface::as_raw(element).is_null()
}

/// Read the UIA runtime id (SAFEARRAY of int32) if available.
fn runtime_id(element: &IUIAutomationElement) -> Option<Vec<i32>> {
    unsafe {
        let psa = element.GetRuntimeId().ok()?;
        if psa.is_null() {
            return None;
        }
        // SAFETY: `psa` is a valid SAFEARRAY owned by this call. Every exit path
        // after this point releases it with SafeArrayDestroy.
        let ids = (|| -> Option<Vec<i32>> {
            let lbound = SafeArrayGetLBound(psa, 1).ok()?;
            let ubound = SafeArrayGetUBound(psa, 1).ok()?;
            let mut data: *mut c_void = std::ptr::null_mut();
            SafeArrayAccessData(psa, &mut data).ok()?;
            let count = (ubound - lbound + 1).max(0) as usize;
            let mut ids = Vec::with_capacity(count);
            if !data.is_null() {
                let slice = std::slice::from_raw_parts(data as *const i32, count);
                ids.extend_from_slice(slice);
            }
            let _ = SafeArrayUnaccessData(psa);
            Some(ids)
        })();
        let _ = SafeArrayDestroy(psa);
        ids.filter(|v| !v.is_empty())
    }
}

fn element_from_uia(
    element: &IUIAutomationElement,
    index: u32,
    depth: u8,
    policy: &PerceptionPolicy,
) -> Option<UiElement> {
    let is_password = unsafe { element.CurrentIsPassword() }
        .map(|b| b.as_bool())
        .unwrap_or(false);
    let offscreen = unsafe { element.CurrentIsOffscreen() }
        .map(|b| b.as_bool())
        .unwrap_or(false);
    if offscreen && !policy.include_offscreen {
        return None;
    }
    let control_type: UIA_CONTROLTYPE_ID = unsafe { element.CurrentControlType() }.ok()?;
    let control_type = control_type.0 as u32;
    let name = unsafe { element.CurrentName() }
        .map(|b| b.to_string())
        .unwrap_or_default();
    let automation_id = unsafe { element.CurrentAutomationId() }
        .map(|b| b.to_string())
        .ok()
        .filter(|s| !s.is_empty());
    let class_name = unsafe { element.CurrentClassName() }
        .map(|b| b.to_string())
        .ok()
        .filter(|s| !s.is_empty());
    let enabled = unsafe { element.CurrentIsEnabled() }
        .map(|b| b.as_bool())
        .unwrap_or(false);
    let has_focus = unsafe { element.CurrentHasKeyboardFocus() }
        .map(|b| b.as_bool())
        .unwrap_or(false);
    let bounds = unsafe { element.CurrentBoundingRectangle() }
        .ok()
        .map(|r| Rect {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        });
    let runtime_id = runtime_id(element);

    let mut result = UiElement {
        index,
        depth,
        control_type,
        role: role_name(control_type),
        name,
        automation_id,
        class_name,
        bounds,
        enabled,
        offscreen,
        is_password,
        runtime_id,
        has_focus,
    };
    sanitize_element(&mut result);
    Some(result)
}
