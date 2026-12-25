//! DPI awareness and monitor topology (physical pixels, per-monitor DPI).

use std::sync::Once;

use windows::core::BOOL;
use windows::Win32::Foundation::{LPARAM, RECT, TRUE};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, MonitorFromWindow, HMONITOR, MONITORINFO,
    MONITORINFOEXW, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::HiDpi::{
    GetDpiForMonitor, GetDpiForWindow, SetProcessDpiAwarenessContext, MDT_EFFECTIVE_DPI,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::GetDesktopWindow;

use crate::context::MonitorInfo;
use crate::contract::Rect;

pub use crate::monitors::scale_percent;

static DPI_INIT: Once = Once::new();

/// Enable Per-Monitor-V2 DPI awareness once. UIA bounds and monitor rectangles
/// are then reported in physical pixels for mixed-DPI multi-monitor setups.
pub fn init_dpi_awareness() {
    DPI_INIT.call_once(|| unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    });
}

fn monitor_from_handle(hmonitor: HMONITOR, index: u32) -> Option<MonitorInfo> {
    unsafe {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        let ptr = &mut info as *mut MONITORINFOEXW as *mut MONITORINFO;
        if !GetMonitorInfoW(hmonitor, ptr).as_bool() {
            return None;
        }
        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        if GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_err()
            || dpi_x == 0
        {
            dpi_x = 96;
        }
        let device = {
            let end = info
                .szDevice
                .iter()
                .position(|c| *c == 0)
                .unwrap_or(info.szDevice.len());
            if end == 0 {
                format!("monitor-{index}")
            } else {
                String::from_utf16_lossy(&info.szDevice[..end])
            }
        };
        let r = info.monitorInfo.rcMonitor;
        let w = info.monitorInfo.rcWork;
        Some(MonitorInfo {
            device,
            bounds: Rect {
                left: r.left,
                top: r.top,
                right: r.right,
                bottom: r.bottom,
            },
            work_area: Rect {
                left: w.left,
                top: w.top,
                right: w.right,
                bottom: w.bottom,
            },
            dpi: dpi_x,
            scale_percent: scale_percent(dpi_x),
            primary: (info.monitorInfo.dwFlags & 1) != 0,
        })
    }
}

struct EnumState {
    monitors: Vec<MonitorInfo>,
    index: u32,
}

unsafe extern "system" fn enum_monitor(
    hmonitor: HMONITOR,
    _hdc: windows::Win32::Graphics::Gdi::HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let state = &mut *(lparam.0 as *mut EnumState);
    if let Some(info) = monitor_from_handle(hmonitor, state.index) {
        state.monitors.push(info);
    }
    state.index += 1;
    TRUE
}

/// All active monitors in physical pixels.
pub fn list_monitors() -> Vec<MonitorInfo> {
    init_dpi_awareness();
    let mut state = EnumState {
        monitors: Vec::new(),
        index: 0,
    };
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitor),
            LPARAM((&mut state as *mut EnumState) as isize),
        );
    }
    state.monitors
}

/// Monitor that contains the given window handle.
pub fn monitor_for_window(hwnd_value: u64) -> Option<MonitorInfo> {
    init_dpi_awareness();
    if hwnd_value == 0 {
        // Desktop window: return the primary monitor.
        return list_monitors().into_iter().find(|m| m.primary);
    }
    unsafe {
        let hwnd = windows::Win32::Foundation::HWND(hwnd_value as usize as *mut std::ffi::c_void);
        let hmonitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if hmonitor.0.is_null() {
            return None;
        }
        let info = monitor_from_handle(hmonitor, 0)?;
        // Refine with per-window DPI (handles dynamic DPI changes).
        let dpi = GetDpiForWindow(hwnd);
        let dpi = if dpi == 0 { info.dpi } else { dpi };
        Some(MonitorInfo {
            dpi,
            scale_percent: scale_percent(dpi),
            ..info
        })
    }
}

/// Ensure the desktop window was touched so the primary monitor path compiles
/// and works even before any foreground window exists.
pub fn primary_monitor() -> Option<MonitorInfo> {
    init_dpi_awareness();
    let _ = unsafe { GetDesktopWindow() };
    list_monitors().into_iter().find(|m| m.primary)
}
