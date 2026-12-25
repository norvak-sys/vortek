//! Platform abstraction for desktop perception, context and controlled interaction.
//!
//! On Windows the native backends are: UI Automation for semantic elements and
//! patterns, `SetWinEventHook` for foreground changes, Windows Graphics Capture
//! for explicit single-frame pixel access, and GDI/HiDpi for monitor topology.

#[cfg(windows)]
mod win;

#[cfg(windows)]
pub use win::{
    capture_window_once, execute_action, execute_action_default, find_visible_windows_for_pid,
    foreground_handle, foreground_window, init_dpi_awareness, last_input_tick, list_monitors,
    monitor_for_window, primary_monitor, process_metrics, pump_foreground_events,
    register_abort_hotkey, take_foreground_event_count, wait_for_foreground_event, window_exists,
    window_info, ForegroundWatcher, HotkeyHandle, UiaSession, WinDesktopBackend,
};

#[cfg(not(windows))]
mod stub;
#[cfg(not(windows))]
pub use stub::*;
