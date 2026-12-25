//! Pure monitor topology and DPI helpers.
//!
//! The Windows backend collects [`MonitorInfo`] records; this module holds the
//! geometry rules (selection, validation, DPI scaling) so multi-monitor and
//! mixed-DPI setups can be tested without hardware.

use crate::context::MonitorInfo;
use crate::contract::Rect;

/// Minimum and maximum accepted DPI values (96 = 100 %, 960 = 1000 %).
pub const MIN_DPI: u32 = 48;
pub const MAX_DPI: u32 = 960;

/// Scale percentage from DPI (96 = 100 %), rounded to the nearest percent.
pub fn scale_percent(dpi: u32) -> u32 {
    if dpi == 0 {
        return 100;
    }
    ((u64::from(dpi) * 100 + 48) / 96) as u32
}

/// Area of the intersection of two rectangles in square pixels (0 if disjoint).
pub fn intersection_area(a: Rect, b: Rect) -> i64 {
    let width = (i64::from(a.right.min(b.right)) - i64::from(a.left.max(b.left))).max(0);
    let height = (i64::from(a.bottom.min(b.bottom)) - i64::from(a.top.max(b.top))).max(0);
    width * height
}

/// Squared distance from a point to the nearest edge of a rectangle (0 inside).
pub fn point_distance_sq(rect: Rect, x: i32, y: i32) -> i64 {
    let dx = if x < rect.left {
        i64::from(rect.left) - i64::from(x)
    } else if x > rect.right {
        i64::from(x) - i64::from(rect.right)
    } else {
        0
    };
    let dy = if y < rect.top {
        i64::from(rect.top) - i64::from(y)
    } else if y > rect.bottom {
        i64::from(y) - i64::from(rect.bottom)
    } else {
        0
    };
    dx * dx + dy * dy
}

/// Monitor that contains the point, or the nearest monitor if none contains it.
/// Ties prefer the primary monitor, then the earlier entry.
pub fn monitor_for_point(x: i32, y: i32, monitors: &[MonitorInfo]) -> Option<MonitorInfo> {
    let mut best: Option<(i64, bool, &MonitorInfo)> = None;
    for m in monitors {
        let distance = point_distance_sq(m.bounds, x, y);
        let candidate = (distance, !m.primary, m);
        best = match best {
            None => Some(candidate),
            Some(current) => {
                if candidate.0 < current.0 || (candidate.0 == current.0 && candidate.1 < current.1) {
                    Some(candidate)
                } else {
                    Some(current)
                }
            }
        };
    }
    best.map(|(_, _, m)| m.clone())
}

/// Monitor with the largest overlap with `rect`. If no monitor overlaps, the
/// monitor nearest to the rectangle center is used. Ties prefer the primary
/// monitor, then the earlier entry.
pub fn monitor_for_rect(rect: Rect, monitors: &[MonitorInfo]) -> Option<MonitorInfo> {
    if monitors.is_empty() {
        return None;
    }
    let mut best: Option<(i64, bool, &MonitorInfo)> = None;
    for m in monitors {
        let overlap = intersection_area(rect, m.bounds);
        let candidate = (overlap, !m.primary, m);
        best = match best {
            None => Some(candidate),
            Some(current) => {
                if candidate.0 > current.0 || (candidate.0 == current.0 && candidate.1 < current.1) {
                    Some(candidate)
                } else {
                    Some(current)
                }
            }
        };
    }
    match best {
        Some((overlap, _, m)) if overlap > 0 => Some(m.clone()),
        _ => {
            let cx = rect.left + (rect.right - rect.left) / 2;
            let cy = rect.top + (rect.bottom - rect.top) / 2;
            monitor_for_point(cx, cy, monitors)
        }
    }
}

/// Pairwise overlap check for non-mirrored layouts (not enforced; mirrors are valid).
pub fn monitors_overlap(a: &MonitorInfo, b: &MonitorInfo) -> bool {
    intersection_area(a.bounds, b.bounds) > 0
}

/// Fail-closed validation of a monitor topology.
pub fn validate_monitors(monitors: &[MonitorInfo]) -> Result<(), String> {
    if monitors.is_empty() {
        return Err("monitor list is empty".into());
    }
    let mut primary_count = 0usize;
    for m in monitors {
        if m.device.trim().is_empty() {
            return Err("monitor device name is empty".into());
        }
        let b = m.bounds;
        if b.right <= b.left || b.bottom <= b.top {
            return Err(format!("monitor '{}' has an empty or inverted bounds rect", m.device));
        }
        let w = m.work_area;
        if w.right < w.left || w.bottom < w.top {
            return Err(format!("monitor '{}' has an inverted work area rect", m.device));
        }
        if w.left < b.left || w.top < b.top || w.right > b.right || w.bottom > b.bottom {
            return Err(format!("monitor '{}' work area exceeds bounds", m.device));
        }
        if !(MIN_DPI..=MAX_DPI).contains(&m.dpi) {
            return Err(format!("monitor '{}' dpi {} out of range", m.device, m.dpi));
        }
        let expected_scale = scale_percent(m.dpi);
        if m.scale_percent != expected_scale {
            return Err(format!(
                "monitor '{}' scale {} does not match dpi {} (expected {})",
                m.device, m.scale_percent, m.dpi, expected_scale
            ));
        }
        if m.primary {
            primary_count += 1;
        }
    }
    if primary_count != 1 {
        return Err(format!("expected exactly one primary monitor, found {primary_count}"));
    }
    let mut seen = std::collections::HashSet::new();
    for m in monitors {
        if !seen.insert(m.device.to_ascii_lowercase()) {
            return Err(format!("duplicate monitor device name '{}'", m.device));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_rounding() {
        assert_eq!(scale_percent(0), 100);
        assert_eq!(scale_percent(96), 100);
        assert_eq!(scale_percent(120), 125);
        assert_eq!(scale_percent(144), 150);
        assert_eq!(scale_percent(168), 175);
        assert_eq!(scale_percent(192), 200);
        assert_eq!(scale_percent(72), 75);
    }
}
