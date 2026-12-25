//! Windows native perception, context and controlled-action backends.

pub mod action;
pub mod backend;
pub mod capture;
pub mod foreground;
pub mod hotkey;
pub mod input;
pub mod metrics;
pub mod monitors;
pub mod uia;

pub use action::{execute_action, execute_action_default};
pub use backend::WinDesktopBackend;
pub use hotkey::{register_abort_hotkey, HotkeyHandle};
pub use capture::capture_window_once;
pub use foreground::{
    find_visible_windows_for_pid, foreground_handle, foreground_window, pump_foreground_events,
    take_foreground_event_count, wait_for_foreground_event, window_exists, window_info,
    ForegroundWatcher,
};
pub use input::last_input_tick;
pub use metrics::process_metrics;
pub use monitors::{init_dpi_awareness, list_monitors, monitor_for_window, primary_monitor};
pub use uia::UiaSession;
