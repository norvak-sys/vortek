//! Small approval broker: create a pending request, decide it with a second
//! call, and expire it after a TTL.

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant, SystemTime},
};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use tokio::sync::watch;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Decision {
    Pending,
    Approved,
    Denied(String),
}

#[derive(Debug, Clone, Serialize)]
pub struct ApprovalView {
    pub id: String,
    pub status: String,
    pub action: String,
    pub detail: Option<String>,
    pub created_at: String,
    pub expires_at: String,
    pub reason: Option<String>,
}

struct Entry {
    action: String,
    detail: Option<String>,
    created_at: SystemTime,
    expires_at: Instant,
    expires_at_system: SystemTime,
    tx: watch::Sender<Decision>,
}

#[derive(Debug)]
pub enum ApprovalError {
    NotFound(String),
    AlreadyDecided(ApprovalView),
}

pub struct ApprovalBroker {
    ttl: Duration,
    entries: Mutex<HashMap<String, Entry>>,
}

impl ApprovalBroker {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub fn create(&self, action: String, detail: Option<String>) -> ApprovalView {
        let now_system = SystemTime::now();
        let now = Instant::now();
        let entry = Entry {
            action,
            detail,
            created_at: now_system,
            expires_at: now + self.ttl,
            expires_at_system: now_system + self.ttl,
            tx: watch::channel(Decision::Pending).0,
        };
        let id = Uuid::new_v4().to_string();
        let view = view_of(&id, &entry, Decision::Pending);
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, entry);
        view
    }

    pub fn get(&self, id: &str) -> Result<ApprovalView, ApprovalError> {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.get_mut(id) else {
            return Err(ApprovalError::NotFound(id.to_string()));
        };
        expire_if_due(entry);
        let decision = entry.tx.borrow().clone();
        let view = view_of(id, entry, decision);
        Ok(view)
    }

    pub fn decide(&self, id: &str, approved: bool) -> Result<ApprovalView, ApprovalError> {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.get_mut(id) else {
            return Err(ApprovalError::NotFound(id.to_string()));
        };
        expire_if_due(entry);
        let current = entry.tx.borrow().clone();
        if current != Decision::Pending {
            return Err(ApprovalError::AlreadyDecided(view_of(id, entry, current)));
        }
        let decision = if approved {
            Decision::Approved
        } else {
            Decision::Denied("denied by approver".to_string())
        };
        entry.tx.send_replace(decision.clone());
        Ok(view_of(id, entry, decision))
    }

    pub async fn wait(&self, id: &str) -> Result<ApprovalView, ApprovalError> {
        let (mut receiver, deadline) = {
            let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = guard.get(id) else {
                return Err(ApprovalError::NotFound(id.to_string()));
            };
            (
                entry.tx.subscribe(),
                tokio::time::Instant::from_std(entry.expires_at),
            )
        };

        loop {
            if let Ok(view) = self.get(id) {
                if view.status != "pending" {
                    return Ok(view);
                }
            } else {
                return Err(ApprovalError::NotFound(id.to_string()));
            }
            match tokio::time::timeout_at(deadline, receiver.changed()).await {
                Ok(Ok(())) => continue,
                Ok(Err(_)) => break,
                Err(_) => {
                    let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(entry) = guard.get_mut(id) {
                        expire_if_due(entry);
                    }
                    break;
                }
            }
        }
        self.get(id)
    }
}

fn expire_if_due(entry: &mut Entry) {
    if *entry.tx.borrow() == Decision::Pending && Instant::now() >= entry.expires_at {
        entry
            .tx
            .send_replace(Decision::Denied("expired after approval TTL".to_string()));
    }
}

fn format_system_time(time: SystemTime) -> String {
    let datetime: DateTime<Utc> = time.into();
    datetime.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn view_of(id: &str, entry: &Entry, decision: Decision) -> ApprovalView {
    let (status, reason) = match decision {
        Decision::Pending => ("pending", None),
        Decision::Approved => ("approved", None),
        Decision::Denied(reason) => ("denied", Some(reason)),
    };
    ApprovalView {
        id: id.to_string(),
        status: status.to_string(),
        action: entry.action.clone(),
        detail: entry.detail.clone(),
        created_at: format_system_time(entry.created_at),
        expires_at: format_system_time(entry.expires_at_system),
        reason,
    }
}
