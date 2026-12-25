//! Per-provider health state and the circuit breaker used by the fallback chain.

use std::{
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use tokio::sync::Mutex;

use crate::provider::Provider;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderStatus {
    Healthy,
    Slow,
    Failed,
}

impl ProviderStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            ProviderStatus::Healthy => "healthy",
            ProviderStatus::Slow => "slow",
            ProviderStatus::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderHealthSnapshot {
    pub status: String,
    pub consecutive_failures: u32,
    pub last_error_at: Option<String>,
    pub open_until: Option<String>,
    pub half_open: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    Allowed { probe: bool },
    Skipped { reason: String },
}

struct HealthState {
    status: ProviderStatus,
    consecutive_failures: u32,
    last_error_at: Option<SystemTime>,
    open_until: Option<Instant>,
    half_open_in_flight: bool,
}

pub struct ProviderRuntime {
    provider: Arc<dyn Provider>,
    health: Mutex<HealthState>,
    failure_threshold: u32,
    cooldown: Duration,
    slow_threshold: Duration,
    configured: bool,
}

impl ProviderRuntime {
    pub fn new(
        provider: Arc<dyn Provider>,
        failure_threshold: u32,
        cooldown: Duration,
        slow_threshold: Duration,
    ) -> Self {
        let configured = provider.key_present();
        Self {
            provider,
            health: Mutex::new(HealthState {
                status: ProviderStatus::Healthy,
                consecutive_failures: 0,
                last_error_at: None,
                open_until: None,
                half_open_in_flight: false,
            }),
            failure_threshold: failure_threshold.max(1),
            cooldown,
            slow_threshold,
            configured,
        }
    }

    pub fn provider(&self) -> &Arc<dyn Provider> {
        &self.provider
    }

    pub fn configured(&self) -> bool {
        self.configured
    }

    pub fn timeout_hint(&self) -> Duration {
        self.provider.timeout_hint().unwrap_or(Duration::from_secs(30))
    }

    pub async fn admit(&self) -> Admission {
        if !self.configured {
            return Admission::Skipped {
                reason: format!(
                    "provider {} has no key configured; skipping",
                    self.provider.name()
                ),
            };
        }
        let mut state = self.health.lock().await;
        if let Some(until) = state.open_until {
            let now = Instant::now();
            if now < until {
                let remaining = until.duration_since(now).as_millis();
                return Admission::Skipped {
                    reason: format!(
                        "provider {} is cooling down; open for another {} ms",
                        self.provider.name(),
                        remaining
                    ),
                };
            }
            if state.half_open_in_flight {
                return Admission::Skipped {
                    reason: format!(
                        "provider {} already has a half-open probe in flight",
                        self.provider.name()
                    ),
                };
            }
            state.half_open_in_flight = true;
            return Admission::Allowed { probe: true };
        }
        Admission::Allowed { probe: false }
    }

    pub async fn record_success(&self, probe: bool, elapsed: Duration) {
        let mut state = self.health.lock().await;
        state.consecutive_failures = 0;
        state.open_until = None;
        state.half_open_in_flight = false;
        state.status = if elapsed >= self.slow_threshold {
            ProviderStatus::Slow
        } else {
            ProviderStatus::Healthy
        };
        let _ = probe;
    }

    pub async fn record_failure(&self, probe: bool) {
        let mut state = self.health.lock().await;
        state.consecutive_failures = state.consecutive_failures.saturating_add(1);
        state.last_error_at = Some(SystemTime::now());
        state.status = ProviderStatus::Failed;
        state.half_open_in_flight = false;
        if probe || state.consecutive_failures >= self.failure_threshold {
            state.open_until = Some(Instant::now() + self.cooldown);
        }
    }

    /// Record an upstream HTTP 429 / rate-limit response. The provider is put
    /// into cooldown immediately, using Retry-After when provided.
    pub async fn record_rate_limit(&self, probe: bool, retry_after: Option<Duration>) {
        let mut state = self.health.lock().await;
        state.consecutive_failures = state.consecutive_failures.saturating_add(1);
        state.last_error_at = Some(SystemTime::now());
        state.status = ProviderStatus::Failed;
        state.half_open_in_flight = false;
        let cooldown = retry_after
            .filter(|value| !value.is_zero())
            .unwrap_or(self.cooldown)
            .min(Duration::from_secs(3600));
        let _ = probe;
        state.open_until = Some(Instant::now() + cooldown);
    }

    pub async fn snapshot(&self) -> ProviderHealthSnapshot {
        let state = self.health.lock().await;
        let now = Instant::now();
        if let Some(until) = state.open_until {
            if now >= until && !state.half_open_in_flight {
                // The next caller will get the single half-open probe.
            }
        }
        ProviderHealthSnapshot {
            status: state.status.as_str().to_string(),
            consecutive_failures: state.consecutive_failures,
            last_error_at: state.last_error_at.map(format_time),
            open_until: state.open_until.map(|until| {
                let remaining = until.saturating_duration_since(now);
                DateTime::<Utc>::from(SystemTime::now() + remaining)
                    .to_rfc3339_opts(SecondsFormat::Millis, true)
            }),
            half_open: state.open_until.map(|until| now >= until).unwrap_or(false)
                || state.half_open_in_flight,
        }
    }
}

fn format_time(time: SystemTime) -> String {
    let datetime: DateTime<Utc> = time.into();
    datetime.to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider() -> Arc<dyn Provider> {
        Arc::new(crate::providers::mock::MockProvider::new(
            "test".to_string(),
            "test-model".to_string(),
            crate::providers::mock::MockBehavior::Success,
            Duration::ZERO,
        ))
    }

    #[tokio::test]
    async fn breaker_opens_after_three_failures_and_allows_one_probe() {
        let runtime = ProviderRuntime::new(
            provider(),
            3,
            Duration::from_millis(40),
            Duration::from_millis(1000),
        );
        for _ in 0..3 {
            assert_eq!(runtime.admit().await, Admission::Allowed { probe: false });
            runtime.record_failure(false).await;
        }
        assert!(matches!(runtime.admit().await, Admission::Skipped { .. }));
        let snapshot = runtime.snapshot().await;
        assert_eq!(snapshot.status, "failed");
        assert_eq!(snapshot.consecutive_failures, 3);
        assert!(snapshot.last_error_at.is_some());

        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(runtime.admit().await, Admission::Allowed { probe: true });
        assert!(matches!(runtime.admit().await, Admission::Skipped { .. }));
        runtime.record_success(true, Duration::from_millis(5)).await;
        let snapshot = runtime.snapshot().await;
        assert_eq!(snapshot.status, "healthy");
        assert_eq!(snapshot.consecutive_failures, 0);
        assert_eq!(runtime.admit().await, Admission::Allowed { probe: false });
    }

    #[tokio::test]
    async fn rate_limit_opens_breaker_immediately_with_retry_after() {
        let runtime = ProviderRuntime::new(
            provider(),
            3,
            Duration::from_secs(60),
            Duration::from_millis(1000),
        );
        runtime
            .record_rate_limit(false, Some(Duration::from_secs(30)))
            .await;
        let snapshot = runtime.snapshot().await;
        assert_eq!(snapshot.status, "failed");
        assert_eq!(snapshot.consecutive_failures, 1);
        assert!(snapshot.open_until.is_some());
        let admission = runtime.admit().await;
        match admission {
            Admission::Skipped { reason } => assert!(reason.contains("cooling down")),
            other => panic!("expected skipped admission, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn slow_success_marks_provider_slow() {
        let runtime = ProviderRuntime::new(
            provider(),
            3,
            Duration::from_secs(60),
            Duration::from_millis(10),
        );
        assert_eq!(runtime.admit().await, Admission::Allowed { probe: false });
        runtime.record_success(false, Duration::from_millis(20)).await;
        assert_eq!(runtime.snapshot().await.status, "slow");
    }
}
