//! Self-measurement of the probe process (CPU time and RAM). No GPU query.

use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

use crate::contract::ProcessMetrics;

fn filetime_to_u64(ft: &FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

pub fn process_metrics() -> ProcessMetrics {
    let mut metrics = ProcessMetrics::default();
    unsafe {
        let process = GetCurrentProcess();
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        if GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user).is_ok() {
            // FILETIME is in 100 ns units.
            metrics.cpu_kernel_ms = filetime_to_u64(&kernel) / 10_000;
            metrics.cpu_user_ms = filetime_to_u64(&user) / 10_000;
        }
        let mut counters = PROCESS_MEMORY_COUNTERS {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            ..Default::default()
        };
        if GetProcessMemoryInfo(process, &mut counters, counters.cb).is_ok() {
            metrics.working_set_kb = (counters.WorkingSetSize as u64) / 1024;
            metrics.private_kb = (counters.PagefileUsage as u64) / 1024;
        }
    }
    metrics
}
