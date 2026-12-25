//! Rotating diagnostic log for V05B-HF01.
//!
//! Every line has a UTC timestamp, level and component. The log never receives
//! tokens, full transcripts or full AI answers; callers log metadata only
//! (turn ids, outcomes, latencies, worker exit codes, recovery events).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_BYTES: u64 = 2 * 1024 * 1024;
const KEEP: u32 = 4;

struct Diag {
    path: PathBuf,
    lock: Mutex<()>,
}

static DIAG: OnceLock<Diag> = OnceLock::new();

pub fn init(path: PathBuf) {
    let _ = DIAG.set(Diag {
        path,
        lock: Mutex::new(()),
    });
}

pub fn path() -> Option<String> {
    DIAG.get().map(|d| d.path.to_string_lossy().to_string())
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn iso_utc_from_ms(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let millis = ms % 1000;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = mp + if mp < 10 { 3 } else { -9 };
    let y = y + if mo <= 2 { 1 } else { 0 };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}.{millis:03}Z")
}

fn rotate_if_needed(path: &Path, incoming: usize) {
    let size = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if size + incoming as u64 <= MAX_BYTES {
        return;
    }
    let base = path.to_string_lossy().to_string();
    let oldest = PathBuf::from(format!("{base}.{KEEP}"));
    let _ = fs::remove_file(&oldest);
    for i in (1..KEEP).rev() {
        let from = PathBuf::from(format!("{base}.{i}"));
        let to = PathBuf::from(format!("{base}.{}", i + 1));
        if from.exists() {
            let _ = fs::rename(from, to);
        }
    }
    let _ = fs::rename(path, PathBuf::from(format!("{base}.1")));
}

pub fn write(level: &str, component: &str, message: &str) {
    let Some(diag) = DIAG.get() else {
        return;
    };
    let clean = message.replace(['\r', '\n'], " ");
    let line = format!(
        "{} [{}] [{}] {}\n",
        iso_utc_from_ms(now_ms()),
        level,
        component,
        clean
    );
    let _guard = match diag.lock.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    if let Some(parent) = diag.path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    rotate_if_needed(&diag.path, line.len());
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&diag.path) {
        let _ = file.write_all(line.as_bytes());
    }
}

pub fn info(component: &str, message: &str) {
    write("INFO", component, message);
}

pub fn warn(component: &str, message: &str) {
    write("WARN", component, message);
}

pub fn error(component: &str, message: &str) {
    write("ERROR", component, message);
}
