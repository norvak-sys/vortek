//! Daily request and estimated-token counters per model, persisted locally.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

use chrono::Utc;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelUsage {
    pub requests: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UsageFile {
    date: String,
    models: BTreeMap<String, ModelUsage>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UsageSnapshot {
    pub date: String,
    pub daily_token_limit: u64,
    pub daily_request_limit: u64,
    pub models: BTreeMap<String, ModelUsage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitError {
    pub scope: &'static str,
    pub model: String,
    pub limit: u64,
    pub used: u64,
    pub requested: u64,
}

impl LimitError {
    pub fn message(&self) -> String {
        match self.scope {
            "tokens" => format!(
                "Daily token limit of {} exceeded for model {} (used {}, requested {}).",
                self.limit, self.model, self.used, self.requested
            ),
            _ => format!(
                "Daily request limit of {} exceeded for model {} (used {}, requested {}).",
                self.limit, self.model, self.used, self.requested
            ),
        }
    }
}

pub struct UsageTracker {
    file: Option<PathBuf>,
    inner: Mutex<UsageFile>,
    daily_token_limit: u64,
    daily_request_limit: u64,
}

impl UsageTracker {
    pub fn new(
        file: Option<PathBuf>,
        daily_token_limit: u64,
        daily_request_limit: u64,
    ) -> Self {
        let mut data = Self::load(file.as_deref());
        Self::roll_date(&mut data);
        Self {
            file,
            inner: Mutex::new(data),
            daily_token_limit,
            daily_request_limit,
        }
    }

    fn load(file: Option<&Path>) -> UsageFile {
        if let Some(path) = file {
            if let Ok(text) = fs::read_to_string(path) {
                if let Ok(parsed) = serde_json::from_str::<UsageFile>(&text) {
                    return parsed;
                }
            }
        }
        UsageFile {
            date: Utc::now().format("%Y-%m-%d").to_string(),
            models: BTreeMap::new(),
        }
    }

    fn roll_date(data: &mut UsageFile) {
        let today = Utc::now().format("%Y-%m-%d").to_string();
        if data.date != today {
            data.date = today;
            data.models.clear();
        }
    }

    fn persist(&self, data: &UsageFile) {
        let Some(path) = &self.file else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let Ok(text) = serde_json::to_string_pretty(data) else {
            return;
        };
        let temp = path.with_extension(format!("tmp-{}", std::process::id()));
        if fs::write(&temp, text).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&temp, fs::Permissions::from_mode(0o600));
            }
            let _ = fs::rename(&temp, path);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
            }
        }
    }

    /// Reserve one request and its estimated prompt tokens. Rejects before
    /// changing counters when a configured limit would be exceeded.
    pub fn begin_request(
        &self,
        model: &str,
        prompt_tokens: u64,
    ) -> Result<(), LimitError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::roll_date(&mut guard);
        let used = guard.models.get(model).cloned().unwrap_or_default();
        let next_total = used.total_tokens.saturating_add(prompt_tokens);
        if next_total > self.daily_token_limit {
            return Err(LimitError {
                scope: "tokens",
                model: model.to_string(),
                limit: self.daily_token_limit,
                used: used.total_tokens,
                requested: prompt_tokens,
            });
        }
        let next_requests = used.requests.saturating_add(1);
        if next_requests > self.daily_request_limit {
            return Err(LimitError {
                scope: "requests",
                model: model.to_string(),
                limit: self.daily_request_limit,
                used: used.requests,
                requested: 1,
            });
        }
        let entry = guard
            .models
            .entry(model.to_string())
            .or_insert_with(ModelUsage::default);
        entry.requests = next_requests;
        entry.prompt_tokens = entry.prompt_tokens.saturating_add(prompt_tokens);
        entry.total_tokens = next_total;
        self.persist(&guard);
        Ok(())
    }

    pub fn add_completion(&self, model: &str, completion_tokens: u64) {
        if completion_tokens == 0 {
            return;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::roll_date(&mut guard);
        let entry = guard
            .models
            .entry(model.to_string())
            .or_insert_with(ModelUsage::default);
        entry.completion_tokens = entry.completion_tokens.saturating_add(completion_tokens);
        entry.total_tokens = entry.total_tokens.saturating_add(completion_tokens);
        self.persist(&guard);
    }

    pub fn snapshot(&self) -> UsageSnapshot {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::roll_date(&mut guard);
        UsageSnapshot {
            date: guard.date.clone(),
            daily_token_limit: self.daily_token_limit,
            daily_request_limit: self.daily_request_limit,
            models: guard.models.clone(),
        }
    }
}
