//! Export service: scope resolution, job queueing, atomic artifact commits.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use localwayback_core::domain::Visibility;
use localwayback_core::ids::now_ms;
use localwayback_core::jobs::{JobContext, JobEnqueuer, JobHandler, JobOutcome};
use localwayback_core::repos::{collections, items as item_repo};
use localwayback_storage::StorageRouter;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tracing::{info, warn};

use crate::build::{self, staging_dir};
use crate::error::ExportError;
use crate::items;
use crate::repo::{self, ExportRecord};
use crate::scope::{BuildOptions, BuildStats, ExportEstimate, ExportFormat, ExportScope, state};

pub const EXPORT_BUILD: &str = "export_build";

/// Coordinates export requests with the database, storage and filesystem.
pub struct ExportService {
    pool: SqlitePool,
    router: Arc<StorageRouter>,
    data_dir: PathBuf,
}

impl ExportService {
    pub fn new(
        pool: SqlitePool,
        router: Arc<StorageRouter>,
        data_dir: impl Into<PathBuf>,
    ) -> Arc<Self> {
        Arc::new(Self {
            pool,
            router,
            data_dir: data_dir.into(),
        })
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub fn exports_dir(&self) -> PathBuf {
        self.data_dir.join("exports")
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Resolve a client scope: collection slugs become ULIDs and inaccessible
    /// items/collections are hidden as 404s.
    pub async fn normalize_scope(&self, scope: &ExportScope) -> Result<ExportScope, ExportError> {
        match scope {
            ExportScope::Archive => Ok(ExportScope::Archive),
            ExportScope::Item { id } => {
                let item = item_repo::get_visible(&self.pool, id)
                    .await?
                    .ok_or_else(|| ExportError::NotFound(format!("item {id}")))?;
                if item.visibility == Visibility::Private.as_str()
                    || item.embargo_until.is_some_and(|until| until > now_ms())
                {
                    return Err(ExportError::NotFound(format!("item {id}")));
                }
                Ok(ExportScope::Item { id: item.id })
            }
            ExportScope::Collection { id } => {
                let found = match collections::get_by_slug(&self.pool, id).await? {
                    Some(found) => Some(found),
                    None => collections::get(&self.pool, id).await?,
                }
                .ok_or_else(|| ExportError::NotFound(format!("collection {id}")))?;
                if found.visibility == Visibility::Private.as_str() {
                    return Err(ExportError::NotFound(format!("collection {id}")));
                }
                Ok(ExportScope::Collection { id: found.id })
            }
        }
    }

    /// Human label stored with the export and shown in the UI.
    pub async fn scope_label(&self, scope: &ExportScope) -> Result<String, ExportError> {
        match scope {
            ExportScope::Archive => Ok("Whole archive".to_string()),
            ExportScope::Item { id } => {
                let item = item_repo::get_visible(&self.pool, id)
                    .await?
                    .ok_or_else(|| ExportError::NotFound(format!("item {id}")))?;
                Ok(item.title)
            }
            ExportScope::Collection { id } => {
                let found = collections::get(&self.pool, id)
                    .await?
                    .ok_or_else(|| ExportError::NotFound(format!("collection {id}")))?;
                Ok(found.name)
            }
        }
    }

    pub async fn estimate(
        &self,
        scope: &ExportScope,
        format: ExportFormat,
    ) -> Result<ExportEstimate, ExportError> {
        items::estimate(&self.pool, scope, format).await
    }

    /// Insert a queued export row and enqueue the build job.
    pub async fn queue(
        &self,
        enqueuer: &dyn JobEnqueuer,
        scope: &ExportScope,
        format: ExportFormat,
    ) -> Result<ExportRecord, ExportError> {
        let scope = self.normalize_scope(scope).await?;
        let label = self.scope_label(&scope).await?;
        let id = repo::create(&self.pool, &scope, &label, format).await?;
        let payload = json!({ "export_id": id });
        match enqueuer.enqueue_job(EXPORT_BUILD, &payload, 20).await {
            Ok(job_id) => {
                repo::set_job(&self.pool, &id, &job_id).await?;
                repo::get(&self.pool, &id)
                    .await?
                    .ok_or_else(|| ExportError::NotFound(format!("export {id}")))
            }
            Err(err) => {
                let _ = repo::delete(&self.pool, &id).await;
                Err(ExportError::Core(err))
            }
        }
    }

    /// Build into staging then atomically rename into `exports/<id>/`.
    pub async fn build_to_final(
        &self,
        export_id: &str,
        scope: &ExportScope,
        format: ExportFormat,
        options: &BuildOptions,
        ctx: Option<&JobContext>,
    ) -> Result<BuildStats, ExportError> {
        let staging = staging_dir(&self.data_dir, export_id);
        let final_dir = self.exports_dir().join(export_id);
        if tokio::fs::try_exists(&staging).await.unwrap_or(false) {
            tokio::fs::remove_dir_all(&staging).await?;
        }
        tokio::fs::create_dir_all(&staging).await?;
        if let Some(parent) = final_dir.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let result = build::build_into(
            &self.pool,
            &self.router,
            scope,
            format,
            &staging,
            options,
            ctx,
        )
        .await;

        match result {
            Ok(stats) => {
                if ctx.is_some_and(JobContext::is_cancelled) {
                    let _ = tokio::fs::remove_dir_all(&staging).await;
                    return Err(ExportError::Cancelled);
                }
                if tokio::fs::try_exists(&final_dir).await.unwrap_or(false) {
                    tokio::fs::remove_dir_all(&final_dir).await?;
                }
                match tokio::fs::rename(&staging, &final_dir).await {
                    Ok(()) => {
                        if format == ExportFormat::Bagit {
                            // Cheap post-commit sanity: the manifest must read
                            // back and cover every payload we wrote.
                            match build::verify_bagit(&final_dir).await {
                                Ok(checked) if checked == stats.payload_files => {}
                                Ok(checked) => {
                                    let _ = tokio::fs::remove_dir_all(&final_dir).await;
                                    return Err(ExportError::Conflict(format!(
                                        "bag verified {checked} payloads, wrote {}",
                                        stats.payload_files
                                    )));
                                }
                                Err(err) => {
                                    let _ = tokio::fs::remove_dir_all(&final_dir).await;
                                    return Err(err);
                                }
                            }
                        }
                        info!(
                            export = export_id,
                            items = stats.items,
                            "export artifact committed"
                        );
                        Ok(stats)
                    }
                    Err(err) => {
                        let _ = tokio::fs::remove_dir_all(&staging).await;
                        Err(ExportError::Io(err))
                    }
                }
            }
            Err(err) => {
                let _ = tokio::fs::remove_dir_all(&staging).await;
                Err(err)
            }
        }
    }

    /// Run one record end-to-end, updating states and progress.
    pub async fn run_record(
        &self,
        record: &ExportRecord,
        ctx: Option<&JobContext>,
    ) -> Result<BuildStats, ExportError> {
        let format = ExportFormat::from_str(&record.format)?;
        let scope = scope_from_record(record)?;
        let options = BuildOptions::default();

        repo::mark_running(&self.pool, &record.id).await?;
        let result = self
            .build_to_final(&record.id, &scope, format, &options, ctx)
            .await;
        match result {
            Ok(stats) => {
                repo::finish_success(
                    &self.pool,
                    &record.id,
                    &self.exports_dir().join(&record.id).to_string_lossy(),
                    stats.bytes,
                    stats.items,
                    &stats.artifact_sha256,
                )
                .await?;
                if let Some(ctx) = ctx {
                    let _ = ctx
                        .report_progress_unthrottled(&json!({
                            "phase": "done",
                            "items_done": stats.items,
                            "items_total": stats.items,
                            "bytes_done": stats.bytes,
                        }))
                        .await;
                }
                Ok(stats)
            }
            Err(err) => {
                let cancelled = matches!(err, ExportError::Cancelled);
                repo::finish_failure(&self.pool, &record.id, &err.to_string(), cancelled).await?;
                Err(err)
            }
        }
    }

    pub async fn get(&self, id: &str) -> Result<Option<ExportRecord>, ExportError> {
        repo::get(&self.pool, id).await
    }

    pub async fn recent(&self, limit: i64) -> Result<Vec<ExportRecord>, ExportError> {
        repo::list_recent(&self.pool, limit).await
    }

    /// Absolute path of a finished artifact, if the row says it exists.
    pub async fn artifact(&self, record: &ExportRecord) -> Result<PathBuf, ExportError> {
        if record.state != state::SUCCEEDED {
            return Err(ExportError::Conflict(format!(
                "export {} is {}",
                record.id, record.state
            )));
        }
        let path = record
            .path
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.exports_dir().join(&record.id));
        if !tokio::fs::try_exists(&path).await.unwrap_or(false) {
            return Err(ExportError::NotFound(format!(
                "artifact for export {}",
                record.id
            )));
        }
        Ok(path)
    }
}

fn scope_from_record(record: &ExportRecord) -> Result<ExportScope, ExportError> {
    match record.scope_kind.as_str() {
        "archive" => Ok(ExportScope::Archive),
        "item" => Ok(ExportScope::Item {
            id: record
                .scope_id
                .clone()
                .ok_or_else(|| ExportError::InvalidInput("item export has no id".to_string()))?,
        }),
        "collection" => Ok(ExportScope::Collection {
            id: record.scope_id.clone().ok_or_else(|| {
                ExportError::InvalidInput("collection export has no id".to_string())
            })?,
        }),
        other => Err(ExportError::InvalidInput(format!(
            "unknown export scope kind {other:?}"
        ))),
    }
}

/// `localwayback-<scope>-<short id>.<ext>` for Content-Disposition.
pub fn download_name(record: &ExportRecord) -> String {
    let base = format!(
        "localwayback-{}-{}",
        items::safe_filename(Some(&record.scope_label), "export"),
        &record.id[..record.id.len().min(8)]
    );
    let ext = ExportFormat::from_str(&record.format)
        .map(|format| format.file_extension())
        .unwrap_or("bin");
    format!("{base}.{ext}")
}

/// Job handler for `export_build`.
pub struct ExportBuildHandler {
    service: Arc<ExportService>,
}

impl ExportBuildHandler {
    pub fn new(service: Arc<ExportService>) -> Arc<Self> {
        Arc::new(Self { service })
    }
}

#[async_trait]
impl JobHandler for ExportBuildHandler {
    fn kind(&self) -> &'static str {
        EXPORT_BUILD
    }

    async fn run(&self, ctx: &JobContext, payload: Value) -> JobOutcome {
        let Some(export_id) = payload.get("export_id").and_then(Value::as_str) else {
            return JobOutcome::Fail {
                error: "invalid export_build payload: missing export_id".to_string(),
            };
        };
        let record = match repo::get(self.service.pool(), export_id).await {
            Ok(Some(record)) => record,
            Ok(None) => {
                return JobOutcome::Fail {
                    error: format!("export {export_id} no longer exists"),
                };
            }
            Err(err) => {
                return JobOutcome::Retry {
                    error: err.to_string(),
                    after: None,
                };
            }
        };
        if record.state == state::SUCCEEDED {
            return JobOutcome::Success;
        }
        if ctx.is_cancelled() {
            let _ = repo::finish_failure(
                self.service.pool(),
                export_id,
                "cancelled before start",
                true,
            )
            .await;
            return JobOutcome::Cancelled;
        }

        match self.service.run_record(&record, Some(ctx)).await {
            Ok(_) => JobOutcome::Success,
            Err(ExportError::Cancelled) => JobOutcome::Cancelled,
            Err(err) => {
                warn!(export = export_id, error = %err, "export build failed");
                JobOutcome::Fail {
                    error: err.to_string(),
                }
            }
        }
    }
}
