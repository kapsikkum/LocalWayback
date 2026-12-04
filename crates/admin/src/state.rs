//! Shared admin state.
//!
//! ## Merging into the server
//!
//! `AdminState` is deliberately separate from the application's `AppState`; it
//! is only the handles the admin surface needs:
//!
//! ```ignore
//! let admin = localwayback_admin::AdminState::new(
//!     state.pool.clone(), state.jobs.clone(), Some(state.router.clone()))
//!     .with_config(state.config.clone());
//! let app = app.merge(localwayback_admin::router(admin));
//! ```
//!
//! The admin crate never renders HTML. The UI crate builds the same state and
//! shares it through axum's `FromRef` composition.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use localwayback_core::config::{AdminConfig, Config};
use localwayback_core::jobs::JobQueue;
use localwayback_storage::StorageRouter;
use sqlx::SqlitePool;

use crate::logs::{self, LogBuffer};

/// Handles used by admin queries, commands and job handlers.
#[derive(Clone)]
pub struct AdminState {
    pub pool: SqlitePool,
    pub jobs: Option<Arc<JobQueue>>,
    pub storage: Option<Arc<StorageRouter>>,
    pub enabled: bool,
    /// The validated configuration loaded at startup, if the caller supplied it.
    pub config: Option<Arc<Config>>,
    /// Data directory, usually from the configuration.
    pub data_dir: Option<PathBuf>,
    /// Ring buffer fed by the process tracing layer.
    pub logs: Arc<LogBuffer>,
    /// Name written to audit rows and `decided_by`. Defaults to
    /// [`SINGLE_OPERATOR`]; request handlers replace it with the signed-in
    /// user through [`AdminState::with_actor`].
    pub actor: String,
}

/// Audit actor when no individual is signed in (`auth.enabled = false`, the
/// CLI and background jobs). Deliberately not a real account name.
pub const SINGLE_OPERATOR: &str = "admin";

/// The caller of an admin request, set by the server's auth middleware.
///
/// As an extractor it falls back to [`SINGLE_OPERATOR`] when the middleware
/// did not run; production routers are always mounted behind it.
#[derive(Debug, Clone)]
pub struct Actor(pub String);

impl Actor {
    pub fn single_operator() -> Self {
        Self(SINGLE_OPERATOR.to_string())
    }
}

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for Actor {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(parts
            .extensions
            .get::<Actor>()
            .cloned()
            .unwrap_or_else(Self::single_operator))
    }
}

impl AdminState {
    /// Build an enabled admin state (the local-use default).
    pub fn new(
        pool: SqlitePool,
        jobs: Option<Arc<JobQueue>>,
        storage: Option<Arc<StorageRouter>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            pool,
            jobs,
            storage,
            enabled: AdminConfig::default().enabled,
            config: None,
            data_dir: None,
            logs: logs::global(),
            actor: SINGLE_OPERATOR.to_string(),
        })
    }

    /// Override the `admin.enabled` flag.
    pub fn with_enabled(self: Arc<Self>, enabled: bool) -> Arc<Self> {
        let mut inner = (*self).clone();
        inner.enabled = enabled;
        Arc::new(inner)
    }

    /// Attach the startup configuration and its data directory.
    pub fn with_config(self: Arc<Self>, config: Arc<Config>) -> Arc<Self> {
        let mut inner = (*self).clone();
        inner.data_dir = Some(config.storage.data_dir.clone());
        inner.config = Some(config);
        Arc::new(inner)
    }

    /// A copy of this state whose audit rows name `actor`.
    pub fn with_actor(self: &Arc<Self>, actor: &Actor) -> Arc<Self> {
        let mut inner = (**self).clone();
        inner.actor = actor.0.clone();
        Arc::new(inner)
    }

    /// Attach the log buffer used by `/admin/logs` and its API.
    pub fn with_logs(self: Arc<Self>, logs: Arc<LogBuffer>) -> Arc<Self> {
        let mut inner = (*self).clone();
        inner.logs = logs;
        Arc::new(inner)
    }

    pub fn config(&self) -> Result<&Arc<Config>, super::AdminError> {
        self.config.as_ref().ok_or(super::AdminError::NoConfig)
    }

    pub fn data_dir(&self) -> Result<&Path, super::AdminError> {
        self.data_dir
            .as_deref()
            .or_else(|| {
                self.config
                    .as_ref()
                    .map(|config| config.storage.data_dir.as_path())
            })
            .ok_or(super::AdminError::NoConfig)
    }

    pub fn jobs(&self) -> Result<&Arc<JobQueue>, super::AdminError> {
        self.jobs.as_ref().ok_or(super::AdminError::NoJobQueue)
    }

    pub fn storage(&self) -> Result<&Arc<StorageRouter>, super::AdminError> {
        self.storage.as_ref().ok_or(super::AdminError::NoStorage)
    }

    pub fn ensure_enabled(&self) -> Result<(), super::AdminError> {
        if self.enabled {
            Ok(())
        } else {
            Err(super::AdminError::Disabled)
        }
    }
}
