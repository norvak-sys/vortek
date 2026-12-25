//! Event-driven adaptive sampling scheduler.
//!
//! Foreground changes trigger an immediate semantic snapshot. Idle time only does a
//! cheap foreground-handle verification, and the keep-alive delay backs off so a
//! static desktop causes no repeated full UI Automation walks.

use serde::{Deserialize, Serialize};

/// Reason a perception step was requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    /// First snapshot after process start.
    Startup,
    /// OS foreground-window event or manual command.
    ForegroundChanged,
    /// User/CLI requested a snapshot directly.
    Manual,
    /// Timer wake-up: verify foreground handle only, snapshot only if it changed.
    IdleVerify,
}

impl Trigger {
    pub fn as_str(&self) -> &'static str {
        match self {
            Trigger::Startup => "startup",
            Trigger::ForegroundChanged => "foreground_change",
            Trigger::Manual => "manual",
            Trigger::IdleVerify => "idle_verify",
        }
    }
}

/// Bounded exponential backoff scheduler for idle verification.
#[derive(Debug, Clone)]
pub struct AdaptiveScheduler {
    min_ms: u64,
    max_ms: u64,
    current_ms: u64,
}

impl AdaptiveScheduler {
    /// `min_ms` must be > 0; `max_ms` is clamped to at least `min_ms`.
    pub fn new(min_ms: u64, max_ms: u64) -> Self {
        let min_ms = min_ms.max(1);
        let max_ms = max_ms.max(min_ms);
        Self {
            min_ms,
            max_ms,
            current_ms: min_ms,
        }
    }

    pub fn current_ms(&self) -> u64 {
        self.current_ms
    }

    /// Record the result of the last perception step.
    /// A semantic change resets the backoff; an unchanged desktop increases it.
    pub fn observe(&mut self, changed: bool) {
        if changed {
            self.current_ms = self.min_ms;
        } else {
            self.current_ms = self.current_ms.saturating_mul(2).min(self.max_ms);
        }
    }

    /// Delay before the next idle verification.
    pub fn next_delay_ms(&self) -> u64 {
        self.current_ms
    }

    /// Wait time when a foreground event already arrived: no timer wait.
    pub fn delay_for(&self, event_pending: bool) -> u64 {
        if event_pending {
            0
        } else {
            self.current_ms
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_caps() {
        let mut s = AdaptiveScheduler::new(750, 5000);
        assert_eq!(s.next_delay_ms(), 750);
        s.observe(false);
        assert_eq!(s.next_delay_ms(), 1500);
        s.observe(false);
        assert_eq!(s.next_delay_ms(), 3000);
        s.observe(false);
        assert_eq!(s.next_delay_ms(), 5000);
        s.observe(false);
        assert_eq!(s.next_delay_ms(), 5000);
    }

    #[test]
    fn change_resets_backoff() {
        let mut s = AdaptiveScheduler::new(750, 5000);
        s.observe(false);
        s.observe(false);
        assert_eq!(s.next_delay_ms(), 3000);
        s.observe(true);
        assert_eq!(s.next_delay_ms(), 750);
    }

    #[test]
    fn degenerate_bounds_are_normalized() {
        let mut s = AdaptiveScheduler::new(0, 0);
        assert_eq!(s.next_delay_ms(), 1);
        s.observe(false);
        assert_eq!(s.next_delay_ms(), 1);
        assert_eq!(s.delay_for(true), 0);
    }
}
