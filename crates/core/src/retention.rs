//! Bounded cleanup of terminal jobs and audit history.
//!
//! Completed jobs and failed/dead-lettered jobs have separate cutoffs
//! (`job_days`, `failed_job_days`) so an operator has time to inspect and
//! retry failures. The sweep is deliberately batched so a multi-million-row
//! purge never holds a SQLite writer lock or a PostgreSQL table lock for long.
//! Every statement is idempotent and safe to run from more than one worker;
//! the worker role only schedules it on the node that holds the scheduler
//! advisory lock.

use serde::Serialize;
use sqlx::AnyPool;

use crate::config::RetentionConfig;
use crate::db;
use crate::error::Result;

#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct SweepReport {
    pub jobs: u64,
    pub audit: u64,
}

/// Delete completed and failed jobs and audit rows older than their cutoffs.
pub async fn sweep(pool: &AnyPool, config: &RetentionConfig, now: i64) -> Result<SweepReport> {
    if !config.enabled {
        return Ok(SweepReport::default());
    }

    let job_cutoff = now.saturating_sub(days_ms(config.job_days));
    let failed_cutoff = now.saturating_sub(days_ms(config.failed_job_days));
    let audit_cutoff = now.saturating_sub(days_ms(config.audit_days));
    let batch = i64::from(config.batch_size);

    let completed = delete_batches(
        pool,
        "DELETE FROM jobs WHERE id IN (
             SELECT id FROM jobs
             WHERE status IN ('succeeded', 'cancelled')
               AND updated_at < ?
             ORDER BY updated_at ASC
             LIMIT ?
         )",
        job_cutoff,
        batch,
    )
    .await?;

    let failed = delete_batches(
        pool,
        "DELETE FROM jobs WHERE id IN (
             SELECT id FROM jobs
             WHERE status IN ('failed', 'dead')
               AND updated_at < ?
             ORDER BY updated_at ASC
             LIMIT ?
         )",
        failed_cutoff,
        batch,
    )
    .await?;

    let audit = delete_batches(
        pool,
        "DELETE FROM audit_log WHERE id IN (
             SELECT id FROM audit_log
             WHERE created_at < ?
             ORDER BY created_at ASC
             LIMIT ?
         )",
        audit_cutoff,
        batch,
    )
    .await?;

    Ok(SweepReport {
        jobs: completed.saturating_add(failed),
        audit,
    })
}

async fn delete_batches(pool: &AnyPool, sql: &str, cutoff: i64, batch: i64) -> Result<u64> {
    let mut total = 0u64;
    loop {
        let result = db::query(sql)
            .bind(cutoff)
            .bind(batch)
            .execute(pool)
            .await?;
        let deleted = result.rows_affected();
        total = total.saturating_add(deleted);
        if deleted < u64::try_from(batch).unwrap_or(u64::MAX) {
            break;
        }
    }
    Ok(total)
}

fn days_ms(days: u64) -> i64 {
    i64::try_from(days.saturating_mul(24 * 60 * 60 * 1000)).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::db::DbBool;
    use crate::repos::audit;

    #[tokio::test]
    async fn prunes_only_old_terminal_jobs_and_audit_rows() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = Config::default();
        config.database.url = format!("sqlite://{}", dir.path().join("db.sqlite").display());
        config.database.max_connections = 2;
        config.storage.data_dir = dir.path().join("data");
        config.storage.tiers[0].root = Some(dir.path().join("hot"));
        config.validate().expect("config");
        let pool = db::connect(&config.database).await.expect("connect");
        db::migrate(&pool).await.expect("migrate");

        let now = 1_000_000_000_i64;
        for (id, status, updated_at) in [
            ("old-ok", "succeeded", now - days_ms(60)),
            ("new-ok", "succeeded", now - days_ms(1)),
            ("old-running", "running", now - days_ms(60)),
            ("old-failed", "failed", now - days_ms(60)),
            ("old-dead", "dead", now - days_ms(60)),
            ("ancient-failed", "failed", now - days_ms(120)),
            ("ancient-dead", "dead", now - days_ms(120)),
        ] {
            db::query(
                "INSERT INTO jobs
                     (id, kind, payload_json, status, run_after, created_at, updated_at)
                 VALUES (?, 'test', '{}', ?, ?, ?, ?)",
            )
            .bind(id)
            .bind(status)
            .bind(now)
            .bind(updated_at)
            .bind(updated_at)
            .execute(&pool)
            .await
            .expect("job");
        }
        for (id, created_at) in [("old-audit", now - days_ms(400)), ("new-audit", now)] {
            audit::append(&pool, "test", "test.action", None, Some(id), None, None)
                .await
                .expect("audit");
            db::query("UPDATE audit_log SET created_at = ? WHERE actor = 'test' AND target_id = ?")
                .bind(created_at)
                .bind(id)
                .execute(&pool)
                .await
                .expect("age audit");
        }

        let report = sweep(&pool, &config.retention, now).await.expect("sweep");
        assert_eq!(report.jobs, 3);
        assert_eq!(report.audit, 1);

        let old: Option<String> = db::query_scalar("SELECT id FROM jobs WHERE id = 'old-ok'")
            .fetch_optional(&pool)
            .await
            .expect("query");
        assert!(old.is_none());
        for kept in ["old-failed", "old-dead"] {
            let row: Option<String> = db::query_scalar("SELECT id FROM jobs WHERE id = ?")
                .bind(kept)
                .fetch_optional(&pool)
                .await
                .expect("query");
            assert_eq!(
                row.as_deref(),
                Some(kept),
                "{kept} must stay within failed_job_days"
            );
        }
        for gone in ["ancient-failed", "ancient-dead"] {
            let row: Option<String> = db::query_scalar("SELECT id FROM jobs WHERE id = ?")
                .bind(gone)
                .fetch_optional(&pool)
                .await
                .expect("query");
            assert!(row.is_none(), "{gone} must be swept after failed_job_days");
        }
        let running: Option<DbBool> =
            db::query_scalar("SELECT 1 FROM jobs WHERE id = 'old-running'")
                .fetch_optional(&pool)
                .await
                .ok()
                .flatten();
        assert!(running.is_some());
    }
}
