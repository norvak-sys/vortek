//! Append-only JSON-lines audit log. It records metadata only: no prompt,
//! completion, header, token or provider key ever reaches this file.

use std::{
    fs::{File, OpenOptions},
    io::Write,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use chrono::{SecondsFormat, Utc};
use serde_json::json;

#[derive(Clone)]
pub struct AuditLogger {
    file: Arc<Mutex<Option<File>>>,
}

impl AuditLogger {
    pub fn new(path: Option<&Path>) -> Result<Self, std::io::Error> {
        let file = match path {
            Some(path) => {
                if let Some(parent) = path.parent() {
                    if !parent.as_os_str().is_empty() {
                        std::fs::create_dir_all(parent)?;
                    }
                }
                Some(OpenOptions::new().create(true).append(true).open(path)?)
            }
            None => None,
        };
        Ok(Self {
            file: Arc::new(Mutex::new(file)),
        })
    }

    pub fn disabled() -> Self {
        Self {
            file: Arc::new(Mutex::new(None)),
        }
    }

    pub fn record(
        &self,
        route: &str,
        provider: &str,
        duration: Duration,
        result: &str,
        reason: Option<&str>,
    ) {
        let Ok(mut guard) = self.file.lock() else {
            return;
        };
        let Some(file) = guard.as_mut() else {
            return;
        };
        let line = json!({
            "ts": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            "route": route,
            "provider": provider,
            "duration_ms": duration.as_millis(),
            "result": result,
            "reason": reason,
        });
        let _ = writeln!(file, "{line}");
        let _ = file.flush();
    }
}
