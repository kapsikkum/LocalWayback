//! Admin job handlers: storage/DB reconciliation (`doctor`) and replica
//! verification for a single blob.

use std::sync::Arc;

use async_trait::async_trait;
use localwayback_core::ids::{new_id, now_ms};
use localwayback_core::jobs::{JobContext, JobHandler, JobOutcome, JobRegistry};
use localwayback_core::repos::{audit, replicas};
use localwayback_storage::StorageRouter;
use localwayback_storage::reconcile::reconcile_tier;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::warn;

pub const DOCTOR: &str = "doctor";
pub const BLOB_VERIFY: &str = "blob_verify";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DoctorPayload {
    #[serde(default)]
    pub fix: bool,
}

/// Reconcile every configured tier against the database.
///
/// The server-side job always fixes (adopt valid orphans, quarantine mismatched
/// objects, mark missing replicas) because an admin pressing "doctor" expects
/// the safe repair, not a read-only report. A `doctor_runs` row records every
/// pass for the dashboard, whether it succeeded or not.
pub struct DoctorHandler {
    router: Arc<StorageRouter>,
}

impl DoctorHandler {
    pub fn new(router: Arc<StorageRouter>) -> Arc<Self> {
        Arc::new(Self { router })
    }
}

#[async_trait]
impl JobHandler for DoctorHandler {
    fn kind(&self) -> &'static str {
        DOCTOR
    }

    async fn run(&self, ctx: &JobContext, payload: Value) -> JobOutcome {
        let payload: DoctorPayload = match serde_json::from_value(payload) {
            Ok(payload) => payload,
            Err(err) => {
                return JobOutcome::Fail {
                    error: format!("invalid doctor payload: {err}"),
                };
            }
        };
        let run_id = new_id();
        let started = now_ms();
        if let Err(err) = localwayback_core::db::query(
            "INSERT INTO doctor_runs (id, started_at, fix) VALUES (?, ?, ?)",
        )
        .bind(&run_id)
        .bind(started)
        .bind(localwayback_core::db::DbBool(payload.fix))
        .execute(ctx.pool())
        .await
        {
            return JobOutcome::Retry {
                error: format!("could not record doctor run: {err}"),
                after: None,
            };
        }

        let names = self.router.tier_names();
        let mut details = Vec::with_capacity(names.len());
        let mut totals = [0i64; 10];
        let mut errors = 0u64;
        let mut last_error: Option<String> = None;

        for name in &names {
            if ctx.is_cancelled() {
                let _ = localwayback_core::db::query("DELETE FROM doctor_runs WHERE id = ?")
                    .bind(&run_id)
                    .execute(ctx.pool())
                    .await;
                return JobOutcome::Cancelled;
            }
            match reconcile_tier(ctx.pool(), &self.router, name, payload.fix).await {
                Ok(report) => {
                    let values = [
                        report.db_replicas,
                        report.storage_files,
                        report.missing_in_storage,
                        report.adopted,
                        report.mismatched,
                        report.orphans,
                        report.quarantined,
                        report.still_missing,
                        report.errors,
                    ];
                    for (slot, value) in totals.iter_mut().zip(values) {
                        *slot = slot.saturating_add(i64::try_from(value).unwrap_or(i64::MAX));
                    }
                    details.push(json!({
                        "tier": report.tier,
                        "db_replicas": report.db_replicas,
                        "storage_files": report.storage_files,
                        "missing_in_storage": report.missing_in_storage,
                        "adopted": report.adopted,
                        "mismatched": report.mismatched,
                        "orphans": report.orphans,
                        "quarantined": report.quarantined,
                        "still_missing": report.still_missing,
                        "errors": report.errors,
                    }));
                }
                Err(err) => {
                    errors += 1;
                    last_error = Some(err.to_string());
                    warn!(tier = %name, error = %err, "doctor reconcile failed");
                    details.push(json!({"tier": name, "error": err.to_string()}));
                }
            }
            ctx.report_progress(&json!({
                "tiers_done": details.len(),
                "tiers_total": names.len(),
            }))
            .await;
        }

        let finished = now_ms();
        let details_json = Value::Array(details).to_string();
        let update = localwayback_core::db::query(
            "UPDATE doctor_runs
             SET finished_at = ?, tier_count = ?, db_replicas = ?, storage_files = ?,
                 missing_in_storage = ?, adopted = ?, mismatched = ?, orphans = ?,
                 quarantined = ?, still_missing = ?, errors = ?, details_json = ?,
                 last_error = ?
             WHERE id = ?",
        )
        .bind(finished)
        .bind(i64::try_from(names.len()).unwrap_or(i64::MAX))
        .bind(totals[0])
        .bind(totals[1])
        .bind(totals[2])
        .bind(totals[3])
        .bind(totals[4])
        .bind(totals[5])
        .bind(totals[6])
        .bind(totals[7])
        .bind(totals[8].saturating_add(i64::try_from(errors).unwrap_or(i64::MAX)))
        .bind(&details_json)
        .bind(last_error.as_deref())
        .bind(&run_id)
        .execute(ctx.pool())
        .await;
        if let Err(err) = update {
            return JobOutcome::Retry {
                error: format!("could not finish doctor run row: {err}"),
                after: None,
            };
        }

        if let Err(err) = audit::append(
            ctx.pool(),
            "doctor",
            "doctor.run",
            Some("doctor_run"),
            Some(&run_id),
            Some(&details_json),
            None,
        )
        .await
        {
            warn!(error = %err, "could not audit doctor run");
        }

        ctx.report_progress(&json!({
            "run_id": run_id,
            "tiers": names.len(),
            "adopted": totals[3],
            "quarantined": totals[6],
            "orphans": totals[5],
            "errors": errors,
        }))
        .await;
        JobOutcome::Success
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlobVerifyPayload {
    pub blob_hash: String,
}

/// Recompute every replica digest for one blob and update its state.
pub struct BlobVerifyHandler {
    router: Arc<StorageRouter>,
}

impl BlobVerifyHandler {
    pub fn new(router: Arc<StorageRouter>) -> Arc<Self> {
        Arc::new(Self { router })
    }
}

#[async_trait]
impl JobHandler for BlobVerifyHandler {
    fn kind(&self) -> &'static str {
        BLOB_VERIFY
    }

    async fn run(&self, ctx: &JobContext, payload: Value) -> JobOutcome {
        let payload: BlobVerifyPayload = match serde_json::from_value(payload) {
            Ok(payload) => payload,
            Err(err) => {
                return JobOutcome::Fail {
                    error: format!("invalid blob_verify payload: {err}"),
                };
            }
        };
        let rows = match replicas::list_for_blob(ctx.pool(), &payload.blob_hash).await {
            Ok(rows) => rows,
            Err(err) => {
                return JobOutcome::Retry {
                    error: format!("could not list replicas: {err}"),
                    after: None,
                };
            }
        };
        if rows.is_empty() {
            return JobOutcome::Fail {
                error: format!("blob {} has no replicas", payload.blob_hash),
            };
        }

        let mut checked = 0u64;
        let mut failed = 0u64;
        let mut errors = 0u64;
        for row in &rows {
            if ctx.is_cancelled() {
                return JobOutcome::Cancelled;
            }
            match self
                .router
                .verify_replica(&payload.blob_hash, &row.tier)
                .await
            {
                Ok(true) => {}
                Ok(false) => failed += 1,
                Err(err) => {
                    errors += 1;
                    warn!(tier = %row.tier, error = %err, "replica verification failed");
                }
            }
            checked += 1;
            ctx.report_progress(&json!({
                "checked": checked,
                "total": rows.len(),
                "failed": failed,
                "errors": errors,
            }))
            .await;
        }

        if let Err(err) = audit::append(
            ctx.pool(),
            "admin",
            "blob.verified",
            Some("blob"),
            Some(&payload.blob_hash),
            Some(
                &json!({
                    "checked": checked,
                    "failed": failed,
                    "errors": errors,
                })
                .to_string(),
            ),
            None,
        )
        .await
        {
            warn!(error = %err, "could not audit blob verification");
        }
        ctx.report_progress(&json!({
            "checked": checked,
            "failed": failed,
            "errors": errors,
        }))
        .await;
        JobOutcome::Success
    }
}

/// Register the admin-only job kinds.
pub fn register_admin_jobs(registry: &mut JobRegistry, router: Arc<StorageRouter>) {
    registry.insert(DoctorHandler::new(router.clone()));
    registry.insert(BlobVerifyHandler::new(router));
}
