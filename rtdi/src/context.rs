//! Versioned, selective desktop context for cognitive consumers.
//!
//! The context is built from a [`PerceptionSnapshot`] and never contains full
//! UI trees in prompts: it selects a bounded, relevance-ranked subset of
//! elements, drops password and off-screen controls, and records freshness,
//! monitor/DPI data and semantic changes between snapshots.

use serde::{Deserialize, Serialize};

use crate::contract::{ForegroundWindow, PerceptionSnapshot, Rect, UiElement};
use crate::reference::UiRef;

pub const SCHEMA_DESKTOP_CONTEXT: &str = "vortek.rtdi.desktop-context.v1";

/// Default maximum number of elements in one desktop context.
pub const DEFAULT_BUDGET_ELEMENTS: u32 = 16;
/// Default maximum age before a context is stale.
pub const DEFAULT_STALE_AFTER_MS: u64 = 3000;
/// Upper bound for the element budget (keeps prompt context small).
pub const MAX_BUDGET_ELEMENTS: u32 = 64;
/// Maximum number of change items per context.
pub const MAX_CHANGES: usize = 24;

/// Policy for context construction. `local_only` must stay `true`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextPolicy {
    pub budget_elements: u32,
    pub stale_after_ms: u64,
    pub local_only: bool,
}

impl Default for ContextPolicy {
    fn default() -> Self {
        Self {
            budget_elements: DEFAULT_BUDGET_ELEMENTS,
            stale_after_ms: DEFAULT_STALE_AFTER_MS,
            local_only: true,
        }
    }
}

/// Monitor with bounds in physical pixels and DPI scaling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub device: String,
    pub bounds: Rect,
    pub work_area: Rect,
    pub dpi: u32,
    pub scale_percent: u32,
    pub primary: bool,
}

/// One selected context element with its stable reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextElement {
    #[serde(flatten)]
    pub reference: UiRef,
    pub bounds: Option<Rect>,
    pub enabled: bool,
    pub interactive: bool,
    pub actionable: bool,
    pub has_focus: bool,
    pub relevance: u8,
    pub reason: String,
}

/// Summary of the selection step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextSummary {
    pub total_elements: u32,
    pub selected_elements: u32,
    pub omitted_elements: u32,
    pub password_elements_excluded: u32,
    pub snapshot_truncated: bool,
}

/// One semantic change compared with the previous snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeItem {
    pub kind: String,
    pub detail: String,
}

/// Freshness state of a context.
pub fn freshness_for(age_ms: u64, stale_after_ms: u64) -> &'static str {
    // Fail-closed boundary: an age at or above the limit is stale.
    if age_ms >= stale_after_ms {
        "stale"
    } else {
        "fresh"
    }
}

/// Selected desktop context handed to cognitive consumers or the vision stage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopContext {
    pub schema: String,
    pub seq: u64,
    pub captured_at_unix_ms: u64,
    pub age_ms: u64,
    pub stale_after_ms: u64,
    /// `fresh`, `stale` or `no_foreground`.
    pub freshness: String,
    pub policy: ContextPolicy,
    pub foreground: Option<ForegroundWindow>,
    pub monitor: Option<MonitorInfo>,
    pub monitors: Vec<MonitorInfo>,
    pub selected: Vec<ContextElement>,
    pub summary: ContextSummary,
    pub changes: Vec<ChangeItem>,
    pub warnings: Vec<String>,
    /// True when the snapshot can serve as input for a later local vision stage.
    pub vision_ready: bool,
}

impl DesktopContext {
    /// Freshness recomputed against a later timestamp (e.g. before a model call).
    pub fn effective_freshness(&self, now_unix_ms: u64) -> &'static str {
        if self.foreground.is_none() {
            return "no_foreground";
        }
        let age = now_unix_ms.saturating_sub(self.captured_at_unix_ms);
        freshness_for(age, self.stale_after_ms)
    }

    /// Fail-closed validation before handing the context to a consumer.
    pub fn validate(&self) -> Result<(), String> {
        if self.schema != SCHEMA_DESKTOP_CONTEXT {
            return Err(format!("unsupported schema: {}", self.schema));
        }
        if !self.policy.local_only {
            return Err("local_only must be true".into());
        }
        if self.policy.budget_elements == 0 || self.policy.budget_elements > MAX_BUDGET_ELEMENTS {
            return Err(format!(
                "budget_elements must be 1..={MAX_BUDGET_ELEMENTS}"
            ));
        }
        if self.selected.len() as u32 > self.policy.budget_elements {
            return Err("selected elements exceed budget".into());
        }
        Ok(())
    }
}

fn is_interactive_role(role: &str) -> bool {
    matches!(
        role,
        "Button"
            | "SplitButton"
            | "Edit"
            | "Hyperlink"
            | "MenuItem"
            | "CheckBox"
            | "RadioButton"
            | "ComboBox"
            | "ListItem"
            | "TabItem"
            | "Slider"
            | "Spinner"
            | "TreeItem"
            | "DataItem"
            | "Thumb"
    )
}

fn is_actionable_role(role: &str) -> bool {
    matches!(
        role,
        "Button" | "SplitButton" | "Hyperlink" | "MenuItem" | "CheckBox" | "RadioButton" | "TabItem"
    )
}

fn is_container_role(role: &str) -> bool {
    matches!(role, "Window" | "Pane" | "Group" | "Custom" | "Document" | "TitleBar")
}

fn element_key(element: &UiElement) -> String {
    match &element.runtime_id {
        Some(id) => {
            let joined: Vec<String> = id.iter().map(|v| v.to_string()).collect();
            format!("rt:{}", joined.join("."))
        }
        None => format!(
            "id:{}|{}|{}",
            element.role,
            element.automation_id.clone().unwrap_or_default(),
            element.name
        ),
    }
}

fn score_element(element: &UiElement) -> (u16, Vec<&'static str>) {
    let interactive = is_interactive_role(&element.role);
    let mut score: u16 = 0;
    let mut reasons: Vec<&'static str> = Vec::new();
    if element.has_focus {
        score += 40;
        reasons.push("focused");
    }
    if interactive {
        if element.name.is_empty() {
            score += 10;
            reasons.push("interactive_unnamed");
        } else {
            score += 30;
            reasons.push("interactive");
        }
    }
    if is_actionable_role(&element.role) {
        score += 15;
        reasons.push("actionable");
    }
    if element.automation_id.is_some() {
        score += 5;
        reasons.push("automation_id");
    }
    if !element.name.is_empty() && !interactive && !is_container_role(&element.role) {
        score += 12;
        reasons.push("named");
    }
    if is_container_role(&element.role) && element.depth == 0 {
        score += 8;
        reasons.push("window_root");
    }
    score = score.saturating_add(10u16.saturating_sub(u16::from(element.depth.min(10))));
    (score, reasons)
}

fn select_elements(elements: &[UiElement], budget: usize) -> Vec<UsizeScore> {
    let mut ranked: Vec<(usize, u16, Vec<&'static str>)> = elements
        .iter()
        .enumerate()
        .filter(|(_, e)| !e.is_password && !e.offscreen)
        .filter(|(_, e)| {
            // Drop unnamed containers (empty panes/groups) to keep context small.
            !(is_container_role(&e.role) && e.name.is_empty() && !e.has_focus)
        })
        .map(|(i, e)| {
            let (score, reasons) = score_element(e);
            (i, score, reasons)
        })
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    ranked.truncate(budget);
    ranked
}

type UsizeScore = (usize, u16, Vec<&'static str>);

fn diff_snapshots(previous: &PerceptionSnapshot, current: &PerceptionSnapshot) -> Vec<ChangeItem> {
    let mut changes: Vec<ChangeItem> = Vec::new();
    let prev_fg = previous.foreground.as_ref();
    let cur_fg = current.foreground.as_ref();
    match (prev_fg, cur_fg) {
        (Some(a), Some(b)) if a.hwnd != b.hwnd => changes.push(ChangeItem {
            kind: "window_change".into(),
            detail: format!(
                "Vordergrundfenster: {} -> {}",
                a.process_name.as_deref().unwrap_or("unbekannt"),
                b.process_name.as_deref().unwrap_or("unbekannt")
            ),
        }),
        (None, Some(b)) => changes.push(ChangeItem {
            kind: "window_change".into(),
            detail: format!("Vordergrundfenster neu: {}", b.title),
        }),
        (Some(a), None) => changes.push(ChangeItem {
            kind: "window_change".into(),
            detail: format!("Vordergrundfenster verloren: {}", a.title),
        }),
        _ => {}
    }
    if let (Some(a), Some(b)) = (prev_fg, cur_fg) {
        if a.hwnd == b.hwnd && a.title != b.title {
            changes.push(ChangeItem {
                kind: "title_change".into(),
                detail: format!("Fenstertitel geändert: {}", b.title),
            });
        }
    }
    if prev_fg.map(|f| f.hwnd) != cur_fg.map(|f| f.hwnd) {
        // Different window: element diff would be noise, report window change only.
        return changes;
    }
    let prev_map: std::collections::HashMap<String, &UiElement> = previous
        .elements
        .iter()
        .map(|e| (element_key(e), e))
        .collect();
    let cur_map: std::collections::HashMap<String, &UiElement> = current
        .elements
        .iter()
        .map(|e| (element_key(e), e))
        .collect();
    let mut added: Vec<&UiElement> = current
        .elements
        .iter()
        .filter(|e| !prev_map.contains_key(&element_key(e)) && !e.is_password)
        .collect();
    added.sort_by_key(|e| e.index);
    for e in added.into_iter().take(MAX_CHANGES) {
        if changes.len() >= MAX_CHANGES {
            break;
        }
        changes.push(ChangeItem {
            kind: "element_added".into(),
            detail: format!("{} '{}'", e.role, e.name),
        });
    }
    let mut removed: Vec<&UiElement> = previous
        .elements
        .iter()
        .filter(|e| !cur_map.contains_key(&element_key(e)) && !e.is_password)
        .collect();
    removed.sort_by_key(|e| e.index);
    for e in removed.into_iter().take(MAX_CHANGES) {
        if changes.len() >= MAX_CHANGES {
            break;
        }
        changes.push(ChangeItem {
            kind: "element_removed".into(),
            detail: format!("{} '{}'", e.role, e.name),
        });
    }
    for (key, before) in &prev_map {
        if changes.len() >= MAX_CHANGES {
            break;
        }
        let Some(after) = cur_map.get(key) else { continue };
        if before.is_password || after.is_password {
            continue;
        }
        if before.name != after.name {
            changes.push(ChangeItem {
                kind: "element_renamed".into(),
                detail: format!("{} '{}' -> '{}'", after.role, before.name, after.name),
            });
        } else if before.enabled != after.enabled {
            changes.push(ChangeItem {
                kind: "element_enabled_changed".into(),
                detail: format!(
                    "{} '{}' enabled: {} -> {}",
                    after.role, after.name, before.enabled, after.enabled
                ),
            });
        }
    }
    changes
}

/// Build a bounded desktop context from a snapshot.
///
/// `now_unix_ms` is injected so freshness can be tested deterministically.
/// `previous` enables change detection (window/title/element changes).
pub fn build_context(
    snapshot: &PerceptionSnapshot,
    monitors: Vec<MonitorInfo>,
    foreground_monitor: Option<MonitorInfo>,
    policy: &ContextPolicy,
    now_unix_ms: u64,
    previous: Option<&PerceptionSnapshot>,
) -> DesktopContext {
    let budget = policy
        .budget_elements
        .clamp(1, MAX_BUDGET_ELEMENTS) as usize;
    let mut warnings: Vec<String> = Vec::new();
    let mut local_policy = *policy;
    if !policy.local_only {
        warnings.push("local_only_forced_true".into());
        local_policy.local_only = true;
    }
    let age_ms = now_unix_ms.saturating_sub(snapshot.captured_at_unix_ms);
    let freshness = match &snapshot.foreground {
        None => "no_foreground",
        Some(_) => freshness_for(age_ms, policy.stale_after_ms),
    };
    let ranked = select_elements(&snapshot.elements, budget);
    let mut selected: Vec<ContextElement> = ranked
        .iter()
        .map(|(index, score, reasons)| {
            let element = &snapshot.elements[*index];
            let reference = match &snapshot.foreground {
                Some(fg) => UiRef::from_element(fg, element),
                None => UiRef {
                    schema: crate::reference::SCHEMA_UI_REF.to_string(),
                    window_hwnd: 0,
                    pid: 0,
                    process_name: None,
                    runtime_id: element.runtime_id.clone(),
                    control_type: element.control_type,
                    role: element.role.clone(),
                    automation_id: element.automation_id.clone(),
                    name: element.name.clone(),
                },
            };
            ContextElement {
                reference,
                bounds: element.bounds,
                enabled: element.enabled,
                interactive: is_interactive_role(&element.role),
                actionable: is_actionable_role(&element.role) && element.enabled,
                has_focus: element.has_focus,
                relevance: (*score).min(255) as u8,
                reason: reasons.join("+"),
            }
        })
        .collect();
    // Emit selected elements in original tree order for stable, readable output.
    selected.sort_by_key(|c| {
        snapshot
            .elements
            .iter()
            .position(|e| {
                e.role == c.reference.role
                    && e.name == c.reference.name
                    && e.runtime_id == c.reference.runtime_id
            })
            .unwrap_or(usize::MAX)
    });
    let total = snapshot.elements.len() as u32;
    let password_excluded = snapshot
        .elements
        .iter()
        .filter(|e| e.is_password)
        .count() as u32;
    let selected_count = selected.len() as u32;
    let omitted = total.saturating_sub(selected_count);
    let changes = previous
        .map(|prev| diff_snapshots(prev, snapshot))
        .unwrap_or_default();
    let mut warnings_all = warnings;
    warnings_all.extend(snapshot.warnings.iter().cloned());
    DesktopContext {
        schema: SCHEMA_DESKTOP_CONTEXT.to_string(),
        seq: snapshot.seq,
        captured_at_unix_ms: snapshot.captured_at_unix_ms,
        age_ms,
        stale_after_ms: policy.stale_after_ms,
        freshness: freshness.to_string(),
        policy: local_policy,
        foreground: snapshot.foreground.clone(),
        monitors,
        monitor: foreground_monitor,
        selected,
        summary: ContextSummary {
            total_elements: total,
            selected_elements: selected_count,
            omitted_elements: omitted,
            password_elements_excluded: password_excluded,
            snapshot_truncated: snapshot.ui.truncated,
        },
        changes,
        warnings: warnings_all,
        vision_ready: snapshot.ready_for_vision && snapshot.foreground.is_some(),
    }
}

