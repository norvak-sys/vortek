//! Foreground window identification, process attribution and change events.

use std::sync::atomic::{AtomicU64, Ordering};

use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, HWND};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible, MsgWaitForMultipleObjects,
    PeekMessageW, TranslateMessage, EVENT_SYSTEM_FOREGROUND, MSG, PM_REMOVE, QS_ALLINPUT,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
};

use crate::contract::{ForegroundWindow, Rect};

static FOREGROUND_EVENTS: AtomicU64 = AtomicU64::new(0);

unsafe extern "system" fn foreground_callback(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    FOREGROUND_EVENTS.fetch_add(1, Ordering::SeqCst);
}

/// Out-of-context `EVENT_SYSTEM_FOREGROUND` hook. Delivered when the thread pumps messages.
pub struct ForegroundWatcher {
    hook: HWINEVENTHOOK,
}

impl ForegroundWatcher {
    pub fn new() -> Result<Self, String> {
        let hook = unsafe {
            SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                None,
                Some(foreground_callback),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        if hook.0.is_null() {
            return Err("SetWinEventHook returned no hook".into());
        }
        Ok(Self { hook })
    }
}

impl Drop for ForegroundWatcher {
    fn drop(&mut self) {
        unsafe {
            let _ = UnhookWinEvent(self.hook);
        }
    }
}

/// Raw foreground window handle value, 0 if there is none.
pub fn foreground_handle() -> u64 {
    let hwnd = unsafe { GetForegroundWindow() };
    hwnd.0 as usize as u64
}

fn window_title(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; (len as usize) + 1];
    let written = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if written <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..written as usize])
}

fn window_class(hwnd: HWND) -> Option<String> {
    let mut buf = [0u16; 256];
    let written = unsafe { GetClassNameW(hwnd, &mut buf) };
    if written <= 0 {
        None
    } else {
        Some(String::from_utf16_lossy(&buf[..written as usize]))
    }
}

fn process_name(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = vec![0u16; 1024];
        let mut size = buf.len() as u32;
        let result = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut size,
        );
        let _ = CloseHandle(handle);
        result.ok()?;
        let full = String::from_utf16_lossy(&buf[..size as usize]);
        Some(
            full.rsplit(['\\', '/'])
                .next()
                .unwrap_or(full.as_str())
                .to_string(),
        )
    }
}

/// Capture active-window metadata. Read-only; no window is activated or modified.
pub fn foreground_window() -> Option<ForegroundWindow> {
    let hwnd = unsafe { GetForegroundWindow() };
    window_info(hwnd)
}

/// Read-only metadata for one window handle.
pub fn window_info(hwnd: HWND) -> Option<ForegroundWindow> {
    if hwnd.0.is_null() {
        return None;
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    let mut rect = windows::Win32::Foundation::RECT::default();
    let bounds = unsafe { GetWindowRect(hwnd, &mut rect) }
        .ok()
        .map(|_| Rect {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        });
    Some(ForegroundWindow {
        hwnd: hwnd.0 as usize as u64,
        title: window_title(hwnd),
        class_name: window_class(hwnd),
        pid,
        process_name: process_name(pid),
        bounds,
        visible: unsafe { IsWindowVisible(hwnd) }.as_bool(),
    })
}

/// True if the window handle still exists.
pub fn window_exists(hwnd_value: u64) -> bool {
    if hwnd_value == 0 {
        return false;
    }
    let hwnd = HWND(hwnd_value as usize as *mut std::ffi::c_void);
    unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(hwnd)) }.as_bool()
}

struct EnumPidState {
    pid: u32,
    windows: Vec<u64>,
}

unsafe extern "system" fn enum_pid_window(
    hwnd: HWND,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::core::BOOL {
    let state = &mut *(lparam.0 as *mut EnumPidState);
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid == state.pid
        && IsWindowVisible(hwnd).as_bool()
        && GetWindowTextLengthW(hwnd) > 0
    {
        state.windows.push(hwnd.0 as usize as u64);
    }
    windows::Win32::Foundation::TRUE
}

/// Visible top-level windows that belong to `pid`. Read-only helper for the
/// controlled test application and window-specific snapshots.
pub fn find_visible_windows_for_pid(pid: u32) -> Vec<u64> {
    let mut state = EnumPidState {
        pid,
        windows: Vec::new(),
    };
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::EnumWindows(
            Some(enum_pid_window),
            windows::Win32::Foundation::LPARAM((&mut state as *mut EnumPidState) as isize),
        );
    }
    state.windows
}

/// Drain pending thread messages so out-of-context WinEvent callbacks run.
pub fn pump_foreground_events() -> u64 {
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }
    FOREGROUND_EVENTS.load(Ordering::SeqCst)
}

/// Number of foreground events observed so far.
pub fn take_foreground_event_count() -> u64 {
    FOREGROUND_EVENTS.load(Ordering::SeqCst)
}

/// Wait up to `timeout_ms` for a foreground event or message. Returns the new event count.
pub fn wait_for_foreground_event(timeout_ms: u64, _previous_count: u64) -> u64 {
    let timeout = timeout_ms.min(u32::MAX as u64) as u32;
    unsafe {
        let _ = MsgWaitForMultipleObjects(None, false, timeout, QS_ALLINPUT);
    }
    pump_foreground_events()
}
