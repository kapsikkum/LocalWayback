//! Worker loop: claim jobs, run handlers, heartbeat the lease, apply outcomes.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::Value;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::error::Result;
use crate::jobs::backoff;
use crate::jobs::queue::JobQueue;
use crate::jobs::{JobRecord, ProgressThrottle};

/// Result a handler returns to the runner.
#[derive(Debug, Clone)]
pub enum JobOutcome {
    /// Completed successfully.
    Success,
    /// Retry later. `after` overrides the computed exponential backoff.
    Retry {
        error: String,
        after: Option<Duration>,
    },
    /// Terminal failure (no retry).
    Fail { error: String },
    /// Handler observed the cancellation token and stopped.
    Cancelled,
}

/// Context handed to a job handler.
pub struct JobContext {
    pub job: JobRecord,
    pool: sqlx::SqlitePool,
    cancel: CancellationToken,
    throttle: ProgressThrottle,
}

impl JobContext {
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    pub fn pool(&self) -> &sqlx::SqlitePool {
        &self.pool
    }

    /// Persist progress, at most once per second. Errors are logged, never
    /// propagated: a progress write must not fail an otherwise good job.
    pub async fn report_progress(&self, progress: &Value) {
        if !self.throttle.should_emit() {
            return;
        }
        if let Err(err) = self.report_progress_unthrottled(progress).await {
            warn!(job = %self.job.id, error = %err, "could not persist job progress");
        }
    }

    /// Bypass the throttle (used for the final progress update).
    pub async fn report_progress_unthrottled(&self, progress: &Value) -> Result<()> {
        let sql = "UPDATE jobs SET progress_json = ?, updated_at = ?
                   WHERE id = ? AND status = 'running' AND locked_by = ?";
        let json = serde_json::to_string(progress)?;
        sqlx::query(sql)
            .bind(json)
            .bind(crate::ids::now_ms())
            .bind(&self.job.id)
            .bind(self.job.locked_by.as_deref())
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

/// A registered job kind.
#[async_trait]
pub trait JobHandler: Send + Sync {
    /// Stable job kind, e.g. `tier_replicate`.
    fn kind(&self) -> &'static str;
    async fn run(&self, ctx: &JobContext, payload: Value) -> JobOutcome;
}

/// Kind → handler mapping.
#[derive(Default)]
pub struct JobRegistry {
    handlers: HashMap<&'static str, Arc<dyn JobHandler>>,
}

impl JobRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, handler: Arc<dyn JobHandler>) {
        self.handlers.insert(handler.kind(), handler);
    }

    pub fn get(&self, kind: &str) -> Option<Arc<dyn JobHandler>> {
        self.handlers.get(kind).cloned()
    }

    pub fn kinds(&self) -> Vec<&'static str> {
        let mut kinds: Vec<&'static str> = self.handlers.keys().copied().collect();
        kinds.sort_unstable();
        kinds
    }
}

/// Worker loop configuration.
#[derive(Debug, Clone)]
pub struct RunnerConfig {
    pub global_concurrency: usize,
    pub tick: Duration,
    /// Per-kind limit; unlisted kinds default to 1.
    pub per_kind: HashMap<String, usize>,
}

impl Default for RunnerConfig {
    fn default() -> Self {
        Self {
            global_concurrency: 4,
            tick: Duration::from_millis(100),
            per_kind: HashMap::new(),
        }
    }
}

impl RunnerConfig {
    pub fn limit_for(&self, kind: &str) -> usize {
        self.per_kind.get(kind).copied().unwrap_or(1).max(1)
    }
}

/// Runs registered jobs until cancelled.
pub struct JobRunner {
    queue: Arc<JobQueue>,
    registry: Arc<JobRegistry>,
    config: RunnerConfig,
    cancel: CancellationToken,
    running_tokens: Mutex<HashMap<String, CancellationToken>>,
}

impl JobRunner {
    pub fn new(queue: Arc<JobQueue>, registry: Arc<JobRegistry>, config: RunnerConfig) -> Self {
        Self {
            queue,
            registry,
            config,
            cancel: CancellationToken::new(),
            running_tokens: Mutex::new(HashMap::new()),
        }
    }

    /// Token that stops the loop and all running handlers.
    pub fn shutdown_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// Cancel one job: persists the cancellation and signals its handler.
    pub async fn cancel_job(&self, id: &str) -> Result<bool> {
        let marked = self.queue.cancel(id).await?;
        if let Some(token) = self.running_tokens.lock().get(id) {
            token.cancel();
        }
        Ok(marked)
    }

    /// Run until the shutdown token fires.
    pub async fn run(self: Arc<Self>) -> Result<()> {
        info!(
            global_concurrency = self.config.global_concurrency,
            kinds = ?self.registry.kinds(),
            "job runner started"
        );

        let mut set: JoinSet<(String, String)> = JoinSet::new();
        let mut counters: HashMap<String, usize> = HashMap::new();
        let mut last_reclaim = std::time::Instant::now();

        loop {
            tokio::select! {
                _ = self.cancel.cancelled() => break,
                joined = set.join_next(), if !set.is_empty() => {
                    self.on_join(joined, &mut counters);
                }
                _ = tokio::time::sleep(self.config.tick) => {}
            }

            if self.cancel.is_cancelled() {
                break;
            }

            if last_reclaim.elapsed() >= Duration::from_secs(5) {
                last_reclaim = std::time::Instant::now();
                match self.queue.reclaim_expired().await {
                    Ok(0) => {}
                    Ok(count) => warn!(count, "reclaimed jobs with expired leases"),
                    Err(err) => error!(error = %err, "could not reclaim expired jobs"),
                }
            }

            self.dispatch(&mut set, &mut counters).await;
        }

        self.shutdown(set).await;
        info!("job runner stopped");
        Ok(())
    }

    fn on_join(
        &self,
        joined: Option<std::result::Result<(String, String), tokio::task::JoinError>>,
        counters: &mut HashMap<String, usize>,
    ) {
        match joined {
            Some(Ok((kind, job_id))) => {
                if let Some(count) = counters.get_mut(&kind) {
                    *count = count.saturating_sub(1);
                }
                self.running_tokens.lock().remove(&job_id);
            }
            Some(Err(err)) => {
                error!(error = %err, "job task panicked");
            }
            None => {}
        }
    }

    async fn dispatch(
        &self,
        set: &mut JoinSet<(String, String)>,
        counters: &mut HashMap<String, usize>,
    ) {
        let running_total: usize = counters.values().sum();
        if running_total >= self.config.global_concurrency {
            return;
        }

        for kind in self.registry.kinds() {
            if self.cancel.is_cancelled() {
                return;
            }
            let running_total: usize = counters.values().sum();
            if running_total >= self.config.global_concurrency {
                return;
            }
            let kind_key = kind.to_string();
            let running = counters.get(&kind_key).copied().unwrap_or(0);
            let limit = self.config.limit_for(kind);
            if running >= limit {
                continue;
            }

            let Some(handler) = self.registry.get(kind) else {
                continue;
            };

            match self.queue.claim(kind, limit).await {
                Ok(Some(job)) => {
                    let token = CancellationToken::new();
                    self.running_tokens
                        .lock()
                        .insert(job.id.clone(), token.clone());
                    *counters.entry(kind_key.clone()).or_default() += 1;
                    let job_id = job.id.clone();
                    let queue = self.queue.clone();
                    set.spawn(async move {
                        execute_job(queue, handler, job, token).await;
                        (kind_key, job_id)
                    });
                }
                Ok(None) => {}
                Err(err) => {
                    error!(kind, error = %err, "could not claim job");
                }
            }
        }
    }

    async fn shutdown(&self, mut set: JoinSet<(String, String)>) {
        for token in self.running_tokens.lock().values() {
            token.cancel();
        }
        if set.is_empty() {
            return;
        }
        debug!(running = set.len(), "draining running jobs");

        let drain = async { while set.join_next().await.is_some() {} };
        if tokio::time::timeout(Duration::from_secs(30), drain)
            .await
            .is_err()
        {
            warn!("job drain timed out; aborting remaining handlers");
            set.abort_all();
            while set.join_next().await.is_some() {}
        }
    }
}

/// Execute one claimed job. Public so tests can drive a single attempt without
/// starting the whole loop.
pub async fn execute_job(
    queue: Arc<JobQueue>,
    handler: Arc<dyn JobHandler>,
    job: JobRecord,
    cancel: CancellationToken,
) {
    let payload = match job.payload() {
        Ok(payload) => payload,
        Err(err) => {
            error!(job = %job.id, error = %err, "job payload is not valid JSON");
            let _ = queue.fail(&job.id, "invalid payload JSON").await;
            return;
        }
    };

    let ctx = JobContext {
        job: job.clone(),
        pool: queue.pool().clone(),
        cancel: cancel.clone(),
        throttle: ProgressThrottle::new(Duration::from_secs(1)),
    };

    if ctx.is_cancelled() {
        let _ = queue.cancel(&job.id).await;
        return;
    }

    let heartbeat_token = CancellationToken::new();
    let heartbeat = spawn_heartbeat(queue.clone(), job.id.clone(), heartbeat_token.clone());

    let outcome = handler.run(&ctx, payload).await;

    heartbeat_token.cancel();
    if let Err(err) = heartbeat.await {
        debug!(job = %job.id, error = %err, "heartbeat task ended early");
    }

    match outcome {
        JobOutcome::Success => {
            if let Err(err) = queue.succeed(&job.id).await {
                error!(job = %job.id, error = %err, "could not mark job succeeded");
            } else {
                debug!(job = %job.id, kind = %job.kind, "job succeeded");
            }
        }
        JobOutcome::Retry { error, after } => {
            let delay = after.unwrap_or_else(|| {
                backoff::delay_for(job.attempts, backoff::DEFAULT_BASE, backoff::DEFAULT_CAP)
            });
            match queue.reschedule(&job, &error, delay).await {
                Ok(true) => warn!(
                    job = %job.id,
                    attempt = job.attempts,
                    delay_ms = delay.as_millis(),
                    error = %error,
                    "job will retry"
                ),
                Ok(false) => {
                    warn!(
                        job = %job.id,
                        attempts = job.attempts,
                        error = %error,
                        "job exhausted attempts and was dead-lettered"
                    );
                    notify_job_failure(&queue, &job, &error).await;
                }
                Err(err) => error!(job = %job.id, error = %err, "could not reschedule job"),
            }
        }
        JobOutcome::Fail { error } => {
            warn!(job = %job.id, error = %error, "job failed permanently");
            if let Err(err) = queue.fail(&job.id, &error).await {
                error!(job = %job.id, error = %err, "could not mark job failed");
            } else {
                notify_job_failure(&queue, &job, &error).await;
            }
        }
        JobOutcome::Cancelled => {
            if let Err(err) = queue.cancel(&job.id).await {
                error!(job = %job.id, error = %err, "could not mark job cancelled");
            }
        }
    }
}

async fn notify_job_failure(queue: &JobQueue, job: &JobRecord, error: &str) {
    let detail = serde_json::json!({
        "job_id": job.id,
        "kind": job.kind,
        "attempts": job.attempts,
        "max_attempts": job.max_attempts,
        "error": error,
    });
    if let Err(err) = crate::repos::notifications::insert(
        queue.pool(),
        "error",
        "job_failed",
        &format!("job {} ({}) failed: {error}", job.id, job.kind),
        Some(&detail),
    )
    .await
    {
        warn!(job = %job.id, error = %err, "could not write job failure notification");
    }
}

fn spawn_heartbeat(
    queue: Arc<JobQueue>,
    job_id: String,
    token: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    let interval = {
        let lease = queue.default_lease();
        (lease / 3).max(Duration::from_millis(50))
    };
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = token.cancelled() => break,
                _ = tokio::time::sleep(interval) => {
                    match queue.heartbeat(&job_id).await {
                        Ok(true) => {}
                        Ok(false) => break,
                        Err(err) => warn!(job = %job_id, error = %err, "heartbeat failed"),
                    }
                }
            }
        }
    })
}
