//! Durable job queue, handlers and the worker loop.
//!
//! Jobs live in SQLite so a crash cannot lose queued work. Workers claim a job
//! with a lease and heartbeat; expired leases are reclaimed. Retries use
//! exponential backoff with jitter and a per-job attempt cap.

pub mod backoff;
pub mod queue;
pub mod runner;

use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

pub use queue::JobQueue;
pub use runner::{JobContext, JobHandler, JobOutcome, JobRegistry, JobRunner, RunnerConfig};

use crate::error::Result;

/// A job row as stored in the database.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct JobRecord {
    pub id: String,
    pub kind: String,
    pub payload_json: String,
    pub status: String,
    pub priority: i64,
    pub attempts: i64,
    pub max_attempts: i64,
    pub run_after: i64,
    pub in_flight_until: Option<i64>,
    pub locked_by: Option<String>,
    pub locked_at: Option<i64>,
    pub progress_json: Option<String>,
    pub last_error: Option<String>,
    pub parent_job_id: Option<String>,
    pub dedupe_key: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl JobRecord {
    /// Parsed payload, if it is valid JSON.
    pub fn payload(&self) -> Result<Value> {
        Ok(serde_json::from_str(&self.payload_json)?)
    }
}

/// Minimal enqueue surface used by the storage router and other subsystems
/// without pulling in the whole worker loop.
#[async_trait]
pub trait JobEnqueuer: Send + Sync {
    async fn enqueue_job(&self, kind: &str, payload: &Value, priority: i64) -> Result<String>;

    /// Enqueue with an exact active-queue dedupe key. Implementations backed by
    /// the durable queue return the existing active job id instead of inserting
    /// a duplicate.
    async fn enqueue_job_deduped(
        &self,
        kind: &str,
        payload: &Value,
        priority: i64,
        _dedupe_key: &str,
    ) -> Result<String> {
        self.enqueue_job(kind, payload, priority).await
    }
}

/// Cooperative cancellation plus throttled progress reporting.
pub struct ProgressThrottle {
    min_interval: Duration,
    last_emit: parking_lot::Mutex<Option<std::time::Instant>>,
}

impl ProgressThrottle {
    pub fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            last_emit: parking_lot::Mutex::new(None),
        }
    }

    /// Returns true when enough time has passed (or this is the first report).
    pub fn should_emit(&self) -> bool {
        let mut last = self.last_emit.lock();
        match *last {
            Some(instant) if instant.elapsed() < self.min_interval => false,
            _ => {
                *last = Some(std::time::Instant::now());
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_reports_are_throttled() {
        let throttle = ProgressThrottle::new(Duration::from_millis(50));
        assert!(throttle.should_emit(), "first report must pass");
        assert!(
            !throttle.should_emit(),
            "immediate second report is throttled"
        );
        std::thread::sleep(Duration::from_millis(60));
        assert!(throttle.should_emit(), "report after the interval passes");
    }
}
