//! Durable frontier facade (§8.5.2).
//!
//! The SQL lives in [`crate::repo`]; this wrapper names the lifecycle so the
//! service reads as `frontier.claim(...)` rather than a pile of queries.
//! `reset_on_startup` is called once when the process boots: an `inflight` row
//! belongs to a request that no longer exists.

use sqlx::SqlitePool;

use localwayback_core::Result as CoreResult;
use localwayback_core::ids::now_ms;

use crate::model::{FrontierEntry, FrontierState};
use crate::repo::{self, EnqueueUrl};

#[derive(Clone)]
pub struct Frontier {
    pool: SqlitePool,
}

impl Frontier {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Requeue every `inflight` row. Called once per process before jobs run.
    pub async fn reset_on_startup(&self) -> CoreResult<u64> {
        repo::reset_inflight(&self.pool, None, None).await
    }

    /// Requeue rows orphaned by a crash, but only ones older than the fetch
    /// timeout (a live worker's row is younger than that).
    pub async fn reset_stale(&self, timeout_ms: i64) -> CoreResult<u64> {
        let cutoff = now_ms().saturating_sub(timeout_ms.max(0));
        repo::reset_inflight(&self.pool, None, Some(cutoff)).await
    }

    pub async fn reset_run(&self, run_id: &str) -> CoreResult<u64> {
        repo::reset_inflight(&self.pool, Some(run_id), None).await
    }

    pub async fn enqueue(&self, run_id: &str, item: &EnqueueUrl) -> CoreResult<bool> {
        repo::enqueue(&self.pool, run_id, item).await
    }

    pub async fn enqueue_many(&self, run_id: &str, items: &[EnqueueUrl]) -> CoreResult<u64> {
        repo::enqueue_many(&self.pool, run_id, items).await
    }

    pub async fn claim(&self, run_id: &str, limit: usize) -> CoreResult<Vec<FrontierEntry>> {
        repo::claim_batch(&self.pool, run_id, limit).await
    }

    pub async fn complete(
        &self,
        run_id: &str,
        url_key: &str,
        state: FrontierState,
        error: Option<&str>,
    ) -> CoreResult<()> {
        repo::complete(&self.pool, run_id, url_key, state, error).await
    }

    pub async fn requeue(
        &self,
        run_id: &str,
        url_key: &str,
        error: Option<&str>,
        after_ms: i64,
    ) -> CoreResult<()> {
        repo::requeue(&self.pool, run_id, url_key, error, after_ms).await
    }

    pub async fn pending(&self, run_id: &str) -> CoreResult<i64> {
        repo::pending_count(&self.pool, run_id).await
    }

    pub async fn count(&self, run_id: &str, state: FrontierState) -> CoreResult<i64> {
        repo::count_state(&self.pool, run_id, state).await
    }

    pub async fn list(
        &self,
        run_id: &str,
        state: Option<FrontierState>,
        limit: i64,
    ) -> CoreResult<Vec<FrontierEntry>> {
        repo::list_frontier(&self.pool, run_id, state, limit).await
    }
}
