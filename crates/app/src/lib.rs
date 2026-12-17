//! Shared application state used by both the JSON API and the HTML UI.
//!
//! Keeping this in its own crate avoids a dependency cycle: the server mounts
//! the UI router, so the UI cannot depend on the server crate for state.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

pub mod jobs;
pub mod preview;

use localwayback_auth::AuthService;
use localwayback_core::config::Config;
use localwayback_core::ids::now_ms;
use localwayback_core::jobs::JobQueue;
use localwayback_ingest::IngestService;
use localwayback_preview::PreviewService;
use localwayback_storage::StorageRouter;
use sqlx::AnyPool;

/// Shared server state.
pub struct AppState {
    pub pool: AnyPool,
    pub router: Arc<StorageRouter>,
    pub ingest: Arc<IngestService>,
    /// Validated configuration, including tier layout and upload limits.
    pub config: Arc<Config>,
    pub data_dir: PathBuf,
    pub auth_enabled: bool,
    /// Password, session, token and login-rate-limit state.
    pub auth: Arc<AuthService>,
    pub started_at_ms: i64,
    pub metrics: Metrics,
    /// The process-local job queue when the caller started one.
    pub jobs: Option<Arc<JobQueue>>,
    /// Cached derivative previews, when `preview.enabled` is true.
    pub previews: Option<Arc<PreviewService>>,
    replay_secret: tokio::sync::OnceCell<Result<[u8; 32], String>>,
}

impl AppState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        pool: AnyPool,
        router: Arc<StorageRouter>,
        ingest: Arc<IngestService>,
        config: Arc<Config>,
        data_dir: PathBuf,
        auth_enabled: bool,
        jobs: Option<Arc<JobQueue>>,
        previews: Option<Arc<PreviewService>>,
    ) -> Arc<Self> {
        let auth = AuthService::new(
            pool.clone(),
            config.auth.clone(),
            config.server.base_url.clone(),
            config.server.public_read,
        );
        Arc::new(Self {
            pool,
            router,
            ingest,
            config,
            data_dir,
            auth_enabled,
            auth,
            started_at_ms: now_ms(),
            metrics: Metrics::default(),
            jobs,
            previews,
            replay_secret: tokio::sync::OnceCell::new(),
        })
    }

    /// Persistent HMAC key for replay-origin tokens, stored in `schema_meta`
    /// so restarts and multiple web nodes agree on the same secret. Database
    /// errors are returned rather than falling back to a per-node random key.
    pub async fn replay_secret(&self) -> Result<[u8; 32], String> {
        self.replay_secret
            .get_or_init(|| async {
                const KEY: &str = "replay_token_secret";
                let read = || {
                    localwayback_core::db::query_scalar::<String>(
                        "SELECT value FROM schema_meta WHERE key = ?",
                    )
                    .bind(KEY)
                    .fetch_optional(&self.pool)
                };
                let parse = |value: String| -> Result<[u8; 32], String> {
                    let bytes = hex::decode(value.trim()).map_err(|err| {
                        format!("schema_meta replay_token_secret is not valid hex: {err}")
                    })?;
                    if bytes.len() != 32 {
                        return Err(format!(
                            "schema_meta replay_token_secret has {} bytes, expected 32",
                            bytes.len()
                        ));
                    }
                    let mut secret = [0u8; 32];
                    secret.copy_from_slice(&bytes);
                    Ok(secret)
                };
                let existing = read()
                    .await
                    .map_err(|err| format!("could not read replay_token_secret: {err}"))?;
                if let Some(value) = existing {
                    return parse(value);
                }
                let candidate = hex::encode(rand::random::<[u8; 32]>());
                localwayback_core::db::query(
                    "INSERT INTO schema_meta (key, value) VALUES (?, ?) \
                     ON CONFLICT (key) DO NOTHING",
                )
                .bind(KEY)
                .bind(&candidate)
                .execute(&self.pool)
                .await
                .map_err(|err| format!("could not store replay_token_secret: {err}"))?;
                let stored = read()
                    .await
                    .map_err(|err| format!("could not read replay_token_secret: {err}"))?
                    .ok_or_else(|| {
                        "replay_token_secret was not stored in schema_meta".to_string()
                    })?;
                parse(stored)
            })
            .await
            .clone()
    }

    pub fn tier_count(&self) -> usize {
        self.config.storage.tiers.len()
    }
}

#[derive(Default)]
pub struct Metrics {
    pub(crate) healthz_requests: AtomicU64,
    pub(crate) readyz_requests: AtomicU64,
    pub(crate) metrics_requests: AtomicU64,
}

impl Metrics {
    pub fn healthz(&self) -> u64 {
        self.healthz_requests.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn readyz(&self) -> u64 {
        self.readyz_requests.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn metrics_request(&self) -> u64 {
        self.metrics_requests.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn healthz_total(&self) -> u64 {
        self.healthz_requests.load(Ordering::Relaxed)
    }

    pub fn readyz_total(&self) -> u64 {
        self.readyz_requests.load(Ordering::Relaxed)
    }

    pub fn metrics_total(&self) -> u64 {
        self.metrics_requests.load(Ordering::Relaxed)
    }

    pub fn total(&self) -> u64 {
        self.healthz_total()
            .saturating_add(self.readyz_total())
            .saturating_add(self.metrics_total())
    }
}
