//! Job handlers for repository and thread synchronisation.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use localwayback_core::jobs::{JobContext, JobHandler, JobOutcome, JobQueue, JobRegistry};
use serde_json::Value;
use tracing::info;

use crate::error::GitError;
use crate::service::GitService;

pub const GIT_REPO_SYNC: &str = "git_repo_sync";
pub const GIT_THREAD_SYNC: &str = "git_thread_sync";

pub struct GitRepoSyncHandler {
    service: Arc<GitService>,
}

impl GitRepoSyncHandler {
    pub fn new(service: Arc<GitService>) -> Arc<Self> {
        Arc::new(Self { service })
    }

    async fn enqueue_threads(&self, ctx: &JobContext, repo_id: &str) {
        let queue = JobQueue::new(ctx.pool().clone(), "git-sync", Duration::from_secs(300));
        let payload = serde_json::json!({ "repo_id": repo_id });
        if let Err(err) = queue.enqueue(GIT_THREAD_SYNC, &payload, 100).await {
            tracing::warn!(repo_id, error = %err, "could not enqueue git_thread_sync");
        }
    }
}

#[async_trait]
impl JobHandler for GitRepoSyncHandler {
    fn kind(&self) -> &'static str {
        GIT_REPO_SYNC
    }

    async fn run(&self, ctx: &JobContext, payload: Value) -> JobOutcome {
        if ctx.is_cancelled() {
            return JobOutcome::Cancelled;
        }
        let Some(repo_id) = payload.get("repo_id").and_then(Value::as_str) else {
            return JobOutcome::Fail {
                error: "git_repo_sync payload needs repo_id".to_string(),
            };
        };
        ctx.report_progress(&serde_json::json!({ "repo_id": repo_id, "phase": "mirror" }))
            .await;
        match self.service.sync_repo(repo_id).await {
            Ok(outcome) => {
                info!(
                    repo_id,
                    head = %outcome.head_sha,
                    changed = outcome.changed,
                    "git repo sync finished"
                );
                ctx.report_progress(&serde_json::json!({
                    "repo_id": repo_id,
                    "phase": "done",
                    "head": outcome.head_sha,
                    "changed": outcome.changed,
                    "bytes": outcome.size_bytes,
                }))
                .await;
                self.enqueue_threads(ctx, repo_id).await;
                JobOutcome::Success
            }
            Err(GitError::RateLimited { reset_at }) => JobOutcome::Retry {
                error: format!("rate limited until {reset_at}"),
                after: Some(Duration::from_secs(60)),
            },
            Err(err) => JobOutcome::Retry {
                error: err.to_string(),
                after: Some(Duration::from_secs(300)),
            },
        }
    }
}

pub struct GitThreadSyncHandler {
    service: Arc<GitService>,
}

impl GitThreadSyncHandler {
    pub fn new(service: Arc<GitService>) -> Arc<Self> {
        Arc::new(Self { service })
    }
}

#[async_trait]
impl JobHandler for GitThreadSyncHandler {
    fn kind(&self) -> &'static str {
        GIT_THREAD_SYNC
    }

    async fn run(&self, ctx: &JobContext, payload: Value) -> JobOutcome {
        if ctx.is_cancelled() {
            return JobOutcome::Cancelled;
        }
        let Some(repo_id) = payload.get("repo_id").and_then(Value::as_str) else {
            return JobOutcome::Fail {
                error: "git_thread_sync payload needs repo_id".to_string(),
            };
        };
        let cursor = payload.get("cursor").and_then(Value::as_str);
        ctx.report_progress(&serde_json::json!({ "repo_id": repo_id, "phase": "threads" }))
            .await;
        match self.service.sync_threads(repo_id, cursor).await {
            Ok(outcome) => {
                if let Some(next_cursor) = outcome.next_cursor.clone() {
                    let queue =
                        JobQueue::new(ctx.pool().clone(), "git-sync", Duration::from_secs(300));
                    let payload = serde_json::json!({
                        "repo_id": repo_id,
                        "cursor": next_cursor,
                    });
                    if let Err(err) = queue.enqueue(GIT_THREAD_SYNC, &payload, 100).await {
                        tracing::warn!(
                            repo_id,
                            error = %err,
                            "could not enqueue next git thread page"
                        );
                    }
                }
                ctx.report_progress(&serde_json::json!({
                    "repo_id": repo_id,
                    "phase": "done",
                    "fetched": outcome.fetched,
                    "updated": outcome.updated,
                    "vanished": outcome.vanished,
                    "not_modified": outcome.not_modified,
                    "attachments_archived": outcome.attachments_archived,
                    "attachments_skipped": outcome.attachments_skipped,
                }))
                .await;
                if cursor.is_none() {
                    match self.service.sync_releases(repo_id).await {
                        Ok(releases) if releases.fetched > 0 || releases.updated > 0 => info!(
                            repo_id,
                            fetched = releases.fetched,
                            updated = releases.updated,
                            vanished = releases.vanished,
                            "git releases sync finished"
                        ),
                        Ok(_) => {}
                        Err(err) => {
                            tracing::warn!(repo_id, error = %err, "git releases sync failed");
                        }
                    }
                    match self.service.sync_discussions(repo_id).await {
                        Ok(discussions) => match &discussions.skipped {
                            Some(reason) => {
                                info!(repo_id, reason = %reason, "git discussions sync skipped");
                            }
                            None => info!(
                                repo_id,
                                fetched = discussions.fetched,
                                updated = discussions.updated,
                                vanished = discussions.vanished,
                                "git discussions sync finished"
                            ),
                        },
                        Err(err) => {
                            tracing::warn!(repo_id, error = %err, "git discussions sync failed");
                        }
                    }
                    match self.service.sync_wiki(repo_id).await {
                        Ok(wiki) => info!(
                            repo_id,
                            available = wiki.available,
                            pages = wiki.pages,
                            updated = wiki.updated,
                            "git wiki sync finished"
                        ),
                        Err(err) => {
                            tracing::warn!(repo_id, error = %err, "git wiki sync failed");
                        }
                    }
                }
                JobOutcome::Success
            }
            Err(GitError::RateLimited { reset_at }) => JobOutcome::Retry {
                error: format!("rate limited until {reset_at}"),
                after: Some(Duration::from_secs(60)),
            },
            Err(GitError::Provider(message)) if message.contains("not a GitHub") => {
                JobOutcome::Fail { error: message }
            }
            Err(err) => JobOutcome::Retry {
                error: err.to_string(),
                after: Some(Duration::from_secs(300)),
            },
        }
    }
}

pub fn register_git_jobs(registry: &mut JobRegistry, service: Arc<GitService>) {
    registry.insert(GitRepoSyncHandler::new(service.clone()));
    registry.insert(GitThreadSyncHandler::new(service));
}
