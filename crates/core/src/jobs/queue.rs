//! Durable job queue backed by SQLite.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use sqlx::{Any, AnyPool};

use crate::domain::JobStatus;
use crate::error::{CoreError, Result};
use crate::ids::{new_id, now_ms};
use crate::jobs::JobEnqueuer;
use crate::jobs::JobRecord;

const JOB_COLUMNS: &str = "id, kind, payload_json, status, priority, attempts,
     max_attempts, run_after, in_flight_until, locked_by, locked_at, progress_json,
     last_error, parent_job_id, dedupe_key, created_at, updated_at";

/// Queue handle. `owner` identifies this process/worker in `locked_by`.
pub struct JobQueue {
    pool: AnyPool,
    owner: String,
    default_lease: Duration,
}

fn is_sqlite_busy(err: &sqlx::Error) -> bool {
    let text = err.to_string().to_ascii_lowercase();
    text.contains("database is locked")
        || text.contains("database is busy")
        || text.contains("busy_snapshot")
        || text.contains("sqlite_busy")
}

impl JobQueue {
    pub fn new(pool: AnyPool, owner: impl Into<String>, default_lease: Duration) -> Self {
        Self {
            pool,
            owner: owner.into(),
            default_lease,
        }
    }

    pub fn pool(&self) -> &AnyPool {
        &self.pool
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn default_lease(&self) -> Duration {
        self.default_lease
    }

    /// Enqueue a job with default retry settings, runnable now.
    pub async fn enqueue(&self, kind: &str, payload: &Value, priority: i64) -> Result<String> {
        self.enqueue_with(kind, payload, priority, now_ms(), 5, None)
            .await
    }

    pub async fn enqueue_with(
        &self,
        kind: &str,
        payload: &Value,
        priority: i64,
        run_after: i64,
        max_attempts: i64,
        parent_job_id: Option<&str>,
    ) -> Result<String> {
        Ok(self
            .enqueue_inner(
                kind,
                payload,
                priority,
                run_after,
                max_attempts,
                parent_job_id,
                None,
            )
            .await?
            .0)
    }

    /// Enqueue with an exact dedupe key. If an active (`queued`/`running`) job
    /// already owns the key, returns that job id with `false`.
    pub async fn enqueue_deduped(
        &self,
        kind: &str,
        payload: &Value,
        priority: i64,
        dedupe_key: &str,
    ) -> Result<(String, bool)> {
        self.enqueue_inner(kind, payload, priority, now_ms(), 5, None, Some(dedupe_key))
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn enqueue_inner(
        &self,
        kind: &str,
        payload: &Value,
        priority: i64,
        run_after: i64,
        max_attempts: i64,
        parent_job_id: Option<&str>,
        dedupe_key: Option<&str>,
    ) -> Result<(String, bool)> {
        if kind.trim().is_empty() {
            return Err(CoreError::InvalidInput(
                "job kind must not be empty".to_string(),
            ));
        }
        if max_attempts < 1 {
            return Err(CoreError::InvalidInput(
                "job max_attempts must be at least 1".to_string(),
            ));
        }
        let payload_json = serde_json::to_string(payload)?;
        let id = new_id();
        let now = now_ms();
        let result = crate::db::query(
            "INSERT INTO jobs
                 (id, kind, payload_json, status, priority, attempts, max_attempts,
                  run_after, progress_json, last_error, parent_job_id, dedupe_key,
                  created_at, updated_at)
             VALUES (?, ?, ?, 'queued', ?, 0, ?, ?, NULL, NULL, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(kind)
        .bind(&payload_json)
        .bind(priority)
        .bind(max_attempts)
        .bind(run_after)
        .bind(parent_job_id)
        .bind(dedupe_key)
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await;
        match result {
            Ok(_) => Ok((id, true)),
            Err(err) => {
                if let Some(key) = dedupe_key
                    && let Some(existing) = crate::db::query_scalar::<String>(
                        "SELECT id FROM jobs
                         WHERE dedupe_key = ? AND status IN ('queued', 'running')
                         LIMIT 1",
                    )
                    .bind(key)
                    .fetch_optional(&self.pool)
                    .await?
                {
                    return Ok((existing, false));
                }
                Err(err.into())
            }
        }
    }

    /// Enqueue a job bound to an upload row, replacing only a missing or
    /// terminal-failed previous job. The conditional update and insert share
    /// one transaction so concurrent callers never create two active jobs.
    pub async fn enqueue_unique_upload_job(
        &self,
        upload_id: &str,
        kind: &str,
        payload: &Value,
        priority: i64,
    ) -> Result<Option<String>> {
        if kind.trim().is_empty() {
            return Err(CoreError::InvalidInput(
                "job kind must not be empty".to_string(),
            ));
        }
        let payload_json = serde_json::to_string(payload)?;
        let id = new_id();
        let now = now_ms();
        let mut tx = self.pool.begin().await?;
        if !crate::db::is_postgres() {
            // Take SQLite's write lock before any read so concurrent callers
            // cannot both hold a read snapshot and then hit BUSY_SNAPSHOT.
            match crate::db::query("UPDATE uploads SET warc_job_id = warc_job_id WHERE id = ?")
                .bind(upload_id)
                .execute(&mut *tx)
                .await
            {
                Ok(_) => {}
                Err(err) if is_sqlite_busy(&err) => {
                    let _ = tx.rollback().await;
                    return Ok(None);
                }
                Err(err) => return Err(err.into()),
            }
        }
        let current: Option<Option<String>> =
            match crate::db::query_scalar("SELECT warc_job_id FROM uploads WHERE id = ?")
                .bind(upload_id)
                .fetch_optional(&mut *tx)
                .await
            {
                Ok(value) => value,
                Err(err) if is_sqlite_busy(&err) => {
                    let _ = tx.rollback().await;
                    return Ok(None);
                }
                Err(err) => return Err(err.into()),
            };
        let Some(current_job) = current else {
            tx.rollback().await?;
            return Ok(None);
        };
        if let Some(job_id) = current_job.as_deref() {
            let status: Option<String> =
                crate::db::query_scalar("SELECT status FROM jobs WHERE id = ?")
                    .bind(job_id)
                    .fetch_optional(&mut *tx)
                    .await?;
            if status
                .as_deref()
                .is_some_and(|status| matches!(status, "queued" | "running" | "succeeded"))
            {
                tx.rollback().await?;
                return Ok(None);
            }
        }
        let cas_sql = if crate::db::is_postgres() {
            "UPDATE uploads SET warc_job_id = ?, updated_at = ?
             WHERE id = ? AND warc_job_id IS NOT DISTINCT FROM ?"
        } else {
            "UPDATE uploads SET warc_job_id = ?, updated_at = ?
             WHERE id = ? AND warc_job_id IS ?"
        };
        let claimed = crate::db::query(cas_sql)
            .bind(&id)
            .bind(now)
            .bind(upload_id)
            .bind(current_job.as_deref())
            .execute(&mut *tx)
            .await?;
        if claimed.rows_affected() != 1 {
            tx.rollback().await?;
            return Ok(None);
        }
        crate::db::query(
            "INSERT INTO jobs
                 (id, kind, payload_json, status, priority, attempts, max_attempts,
                  run_after, progress_json, last_error, parent_job_id, created_at, updated_at)
             VALUES (?, ?, ?, 'queued', ?, 0, 5, ?, NULL, NULL, NULL, ?, ?)",
        )
        .bind(&id)
        .bind(kind)
        .bind(&payload_json)
        .bind(priority)
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(id))
    }

    pub async fn get(&self, id: &str) -> Result<Option<JobRecord>> {
        let sql = format!("SELECT {JOB_COLUMNS} FROM jobs WHERE id = ?");
        let row = crate::db::query_as::<JobRecord>(&sql)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row)
    }

    /// Atomically claim one queued job of `kind`.
    ///
    /// Uses `BEGIN IMMEDIATE` so two SQLite writers cannot claim the same row.
    /// The SQL guard refuses to exceed `per_kind_limit` running jobs even if a
    /// second process races us.
    pub async fn claim(&self, kind: &str, per_kind_limit: usize) -> Result<Option<JobRecord>> {
        if per_kind_limit == 0 {
            return Ok(None);
        }
        let now = now_ms();
        let lease_ms = i64::try_from(self.default_lease.as_millis()).unwrap_or(i64::MAX);
        let lease_until = now.saturating_add(lease_ms);

        if crate::db::is_postgres() {
            return self
                .claim_postgres(kind, per_kind_limit as i64, now, lease_until)
                .await;
        }

        let mut conn = self.pool.acquire().await?;
        crate::db::query("BEGIN IMMEDIATE")
            .execute(&mut *conn)
            .await?;

        let outcome = self
            .claim_inner(&mut conn, kind, per_kind_limit as i64, now, lease_until)
            .await;

        match outcome {
            Ok(job) => match crate::db::query("COMMIT").execute(&mut *conn).await {
                Ok(_) => Ok(job),
                Err(err) => {
                    let _ = crate::db::query("ROLLBACK").execute(&mut *conn).await;
                    Err(err.into())
                }
            },
            Err(err) => {
                let _ = crate::db::query("ROLLBACK").execute(&mut *conn).await;
                Err(err)
            }
        }
    }

    async fn claim_postgres(
        &self,
        kind: &str,
        per_kind_limit: i64,
        now: i64,
        lease_until: i64,
    ) -> Result<Option<JobRecord>> {
        let mut tx = self.pool.begin().await?;
        // Serialize claims of one kind so the running-count guard cannot be
        // raced by two transactions that both see room for one more job.
        crate::db::query("SELECT pg_advisory_xact_lock(hashtextextended(?, 0))")
            .bind(kind)
            .execute(&mut *tx)
            .await?;
        let sql = format!(
            "SELECT {JOB_COLUMNS} FROM jobs
             WHERE status = 'queued'
               AND kind = ?
               AND run_after <= ?
               AND NOT EXISTS (
                   SELECT 1 FROM job_kind_config paused
                   WHERE paused.kind = jobs.kind AND paused.concurrency = 0
               )
               AND (SELECT COUNT(*) FROM jobs running
                    WHERE running.status = 'running' AND running.kind = jobs.kind) < ?
             ORDER BY priority DESC, run_after ASC, created_at ASC, id ASC
             LIMIT 1
             FOR UPDATE SKIP LOCKED"
        );
        let selected = crate::db::query_as::<JobRecord>(&sql)
            .bind(kind)
            .bind(now)
            .bind(per_kind_limit)
            .fetch_optional(&mut *tx)
            .await?;

        let Some(mut job) = selected else {
            tx.commit().await?;
            return Ok(None);
        };

        let updated = crate::db::query(
            "UPDATE jobs
             SET status = 'running', attempts = attempts + 1, locked_by = ?,
                 locked_at = ?, in_flight_until = ?, updated_at = ?
             WHERE id = ? AND status = 'queued'",
        )
        .bind(&self.owner)
        .bind(now)
        .bind(lease_until)
        .bind(now)
        .bind(&job.id)
        .execute(&mut *tx)
        .await?;

        if updated.rows_affected() != 1 {
            tx.rollback().await?;
            return Ok(None);
        }
        tx.commit().await?;

        job.status = JobStatus::Running.as_str().to_string();
        job.attempts += 1;
        job.locked_by = Some(self.owner.clone());
        job.locked_at = Some(now);
        job.in_flight_until = Some(lease_until);
        job.updated_at = now;
        Ok(Some(job))
    }

    async fn claim_inner(
        &self,
        conn: &mut sqlx::pool::PoolConnection<Any>,
        kind: &str,
        per_kind_limit: i64,
        now: i64,
        lease_until: i64,
    ) -> Result<Option<JobRecord>> {
        let sql = format!(
            "SELECT {JOB_COLUMNS} FROM jobs
             WHERE status = 'queued'
               AND kind = ?
               AND run_after <= ?
               AND NOT EXISTS (
                   SELECT 1 FROM job_kind_config paused
                   WHERE paused.kind = jobs.kind AND paused.concurrency = 0
               )
               AND (SELECT COUNT(*) FROM jobs running
                    WHERE running.status = 'running' AND running.kind = jobs.kind) < ?
             ORDER BY priority DESC, run_after ASC, created_at ASC, id ASC
             LIMIT 1"
        );
        let selected = crate::db::query_as::<JobRecord>(&sql)
            .bind(kind)
            .bind(now)
            .bind(per_kind_limit)
            .fetch_optional(&mut **conn)
            .await?;

        let Some(mut job) = selected else {
            return Ok(None);
        };

        let updated = crate::db::query(
            "UPDATE jobs
             SET status = 'running', attempts = attempts + 1, locked_by = ?,
                 locked_at = ?, in_flight_until = ?, updated_at = ?
             WHERE id = ? AND status = 'queued'",
        )
        .bind(&self.owner)
        .bind(now)
        .bind(lease_until)
        .bind(now)
        .bind(&job.id)
        .execute(&mut **conn)
        .await?;

        if updated.rows_affected() != 1 {
            return Ok(None);
        }

        job.status = JobStatus::Running.as_str().to_string();
        job.attempts += 1;
        job.locked_by = Some(self.owner.clone());
        job.locked_at = Some(now);
        job.in_flight_until = Some(lease_until);
        job.updated_at = now;
        Ok(Some(job))
    }

    /// Extend the lease for a running job. Returns false if it is no longer ours.
    pub async fn heartbeat(&self, id: &str) -> Result<bool> {
        let now = now_ms();
        let lease_ms = i64::try_from(self.default_lease.as_millis()).unwrap_or(i64::MAX);
        let result = crate::db::query(
            "UPDATE jobs SET in_flight_until = ?, updated_at = ?
             WHERE id = ? AND status = 'running' AND locked_by = ?",
        )
        .bind(now.saturating_add(lease_ms))
        .bind(now)
        .bind(id)
        .bind(&self.owner)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn succeed(&self, id: &str) -> Result<()> {
        crate::db::query(
            "UPDATE jobs
             SET status = 'succeeded', in_flight_until = NULL, locked_by = NULL,
                 last_error = NULL, updated_at = ?
             WHERE id = ? AND status = 'running'",
        )
        .bind(now_ms())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Permanently fail a job.
    pub async fn fail(&self, id: &str, error: &str) -> Result<()> {
        crate::db::query(
            "UPDATE jobs
             SET status = 'failed', in_flight_until = NULL, locked_by = NULL,
                 last_error = ?, updated_at = ?
             WHERE id = ? AND status IN ('queued', 'running')",
        )
        .bind(error)
        .bind(now_ms())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Requeue a job, or dead-letter it when attempts are exhausted.
    ///
    /// Returns `true` when the job was requeued.
    pub async fn reschedule(&self, job: &JobRecord, error: &str, delay: Duration) -> Result<bool> {
        let now = now_ms();
        if job.attempts >= job.max_attempts {
            crate::db::query(
                "UPDATE jobs
                 SET status = 'dead', in_flight_until = NULL, locked_by = NULL,
                     last_error = ?, updated_at = ?
                 WHERE id = ? AND status = 'running'",
            )
            .bind(error)
            .bind(now)
            .bind(&job.id)
            .execute(&self.pool)
            .await?;
            return Ok(false);
        }

        let delay_ms = i64::try_from(delay.as_millis()).unwrap_or(i64::MAX);
        crate::db::query(
            "UPDATE jobs
             SET status = 'queued', in_flight_until = NULL, locked_by = NULL,
                 run_after = ?, last_error = ?, updated_at = ?
             WHERE id = ? AND status = 'running'",
        )
        .bind(now.saturating_add(delay_ms))
        .bind(error)
        .bind(now)
        .bind(&job.id)
        .execute(&self.pool)
        .await?;
        Ok(true)
    }

    /// Request cancellation. Running handlers observe it through their token.
    pub async fn cancel(&self, id: &str) -> Result<bool> {
        let result = crate::db::query(
            "UPDATE jobs SET status = 'cancelled', in_flight_until = NULL,
                 locked_by = NULL, updated_at = ?
             WHERE id = ? AND status IN ('queued', 'running')",
        )
        .bind(now_ms())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Reclaim jobs whose lease expired (crashed workers).
    ///
    /// Jobs that already used all attempts become `dead`. Returns the number of
    /// rows reclaimed.
    pub async fn reclaim_expired(&self) -> Result<u64> {
        let now = now_ms();

        let dead = crate::db::query(
            "UPDATE jobs
             SET status = 'dead', in_flight_until = NULL, locked_by = NULL,
                 last_error = 'lease expired after final attempt', updated_at = ?
             WHERE status = 'running'
               AND in_flight_until IS NOT NULL AND in_flight_until < ?
               AND attempts >= max_attempts",
        )
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await?
        .rows_affected();

        let requeued = crate::db::query(
            "UPDATE jobs
             SET status = 'queued', in_flight_until = NULL, locked_by = NULL,
                 last_error = 'lease expired; worker presumed dead', updated_at = ?
             WHERE status = 'running'
               AND in_flight_until IS NOT NULL AND in_flight_until < ?",
        )
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await?
        .rows_affected();

        Ok(dead + requeued)
    }

    /// Throttled progress update for a running job we own.
    pub async fn update_progress(&self, id: &str, progress: &Value) -> Result<()> {
        let json = serde_json::to_string(progress)?;
        crate::db::query(
            "UPDATE jobs SET progress_json = ?, updated_at = ?
             WHERE id = ? AND status = 'running' AND locked_by = ?",
        )
        .bind(json)
        .bind(now_ms())
        .bind(id)
        .bind(&self.owner)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn count_running(&self, kind: &str) -> Result<i64> {
        let count: i64 = crate::db::query_scalar(
            "SELECT COUNT(*) FROM jobs WHERE status = 'running' AND kind = ?",
        )
        .bind(kind)
        .fetch_one(&self.pool)
        .await?;
        Ok(count)
    }

    pub async fn stats(&self) -> Result<Vec<(String, i64)>> {
        let rows: Vec<(String, i64)> = crate::db::query_as(
            "SELECT status, COUNT(*) FROM jobs GROUP BY status ORDER BY status",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn list(&self, limit: i64) -> Result<Vec<JobRecord>> {
        let sql =
            format!("SELECT {JOB_COLUMNS} FROM jobs ORDER BY created_at DESC, id DESC LIMIT ?");
        let rows = crate::db::query_as::<JobRecord>(&sql)
            .bind(limit)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows)
    }
}

#[async_trait]
impl JobEnqueuer for JobQueue {
    async fn enqueue_job(&self, kind: &str, payload: &Value, priority: i64) -> Result<String> {
        self.enqueue(kind, payload, priority).await
    }

    async fn enqueue_job_deduped(
        &self,
        kind: &str,
        payload: &Value,
        priority: i64,
        dedupe_key: &str,
    ) -> Result<String> {
        Ok(self
            .enqueue_deduped(kind, payload, priority, dedupe_key)
            .await?
            .0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DatabaseConfig;
    use crate::db;

    async fn queue() -> (tempfile::TempDir, JobQueue) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("q.db");
        let pool = db::connect(&DatabaseConfig {
            url: format!("sqlite://{}", path.display()),
            max_connections: 2,
        })
        .await
        .expect("connect");
        db::migrate(&pool).await.expect("migrate");
        (dir, JobQueue::new(pool, "worker-a", Duration::from_secs(2)))
    }

    #[tokio::test]
    async fn claim_lease_and_reclaim() {
        let (_dir, queue) = queue().await;
        let id = queue
            .enqueue("demo", &serde_json::json!({"n": 1}), 0)
            .await
            .expect("enqueue");

        let claimed = queue.claim("demo", 1).await.expect("claim").expect("job");
        assert_eq!(claimed.id, id);
        assert_eq!(claimed.attempts, 1);
        assert!(queue.claim("demo", 1).await.expect("claim").is_none());

        // Force the lease to be expired.
        crate::db::query("UPDATE jobs SET in_flight_until = ? WHERE id = ?")
            .bind(now_ms() - 1_000)
            .bind(&id)
            .execute(queue.pool())
            .await
            .expect("expire");

        assert_eq!(queue.reclaim_expired().await.expect("reclaim"), 1);
        let second = queue.claim("demo", 1).await.expect("claim").expect("job");
        assert_eq!(second.attempts, 2);
        queue.succeed(&id).await.expect("succeed");
        let status = queue.get(&id).await.expect("get").expect("row");
        assert_eq!(status.status, "succeeded");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sqlite_unique_upload_job_survives_concurrent_enqueue() {
        let (_dir, queue) = queue().await;
        let upload_id = new_id();
        crate::repos::uploads::create(
            queue.pool(),
            &crate::repos::uploads::NewUpload {
                id: upload_id.clone(),
                user_id: None,
                filename: "concurrent.warc".to_string(),
                filename_raw: None,
                claimed_mime: None,
                size_hint: Some(10),
                chunk_size: 10,
                temp_path: "/tmp/concurrent.part".to_string(),
                collection_id: None,
                tags_json: None,
                expires_at: now_ms() + 60_000,
            },
        )
        .await
        .expect("upload");
        let peer = JobQueue::new(queue.pool().clone(), "worker-b", Duration::from_secs(2));
        let payload = serde_json::json!({"upload_id": upload_id});
        let (first, second) = tokio::join!(
            queue.enqueue_unique_upload_job(&upload_id, "warc_index", &payload, 20),
            peer.enqueue_unique_upload_job(&upload_id, "warc_index", &payload, 20)
        );
        let first = first.expect("first enqueue");
        let second = second.expect("second enqueue");
        assert_eq!(
            usize::from(first.is_some()) + usize::from(second.is_some()),
            1,
            "exactly one concurrent enqueue wins"
        );
        let jobs: i64 =
            crate::db::query_scalar("SELECT COUNT(*) FROM jobs WHERE kind = 'warc_index'")
                .fetch_one(queue.pool())
                .await
                .expect("count");
        assert_eq!(jobs, 1);
        let bound = crate::repos::uploads::warc_job_id(queue.pool(), &upload_id)
            .await
            .expect("bound");
        assert_eq!(bound, first.or(second));
    }

    #[tokio::test]
    async fn dedupe_key_collapses_active_jobs_and_frees_on_success() {
        let (_dir, queue) = queue().await;
        let (first, inserted) = queue
            .enqueue_deduped("demo", &serde_json::json!({"n": 1}), 0, "listing:one")
            .await
            .expect("enqueue");
        assert!(inserted);
        let (duplicate, inserted_again) = queue
            .enqueue_deduped("demo", &serde_json::json!({"n": 2}), 0, "listing:one")
            .await
            .expect("duplicate");
        assert_eq!(duplicate, first);
        assert!(!inserted_again);
        assert_eq!(queue.list(10).await.expect("list").len(), 1);

        let job = queue.claim("demo", 1).await.expect("claim").expect("job");
        assert_eq!(job.id, first);
        queue.succeed(&first).await.expect("succeed");
        let (next, inserted_after_success) = queue
            .enqueue_deduped("demo", &serde_json::json!({"n": 3}), 0, "listing:one")
            .await
            .expect("next");
        assert_ne!(next, first);
        assert!(inserted_after_success);
    }

    #[tokio::test]
    async fn reschedule_dead_letters_after_max_attempts() {
        let (_dir, queue) = queue().await;
        let id = queue
            .enqueue_with("demo", &serde_json::json!({}), 0, now_ms(), 1, None)
            .await
            .expect("enqueue");
        let job = queue.claim("demo", 1).await.expect("claim").expect("job");
        assert!(
            !queue
                .reschedule(&job, "boom", Duration::ZERO)
                .await
                .expect("reschedule")
        );
        let row = queue.get(&id).await.expect("get").expect("row");
        assert_eq!(row.status, "dead");
        assert_eq!(row.last_error.as_deref(), Some("boom"));
    }
}
