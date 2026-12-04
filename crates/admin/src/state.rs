//! Shared admin state.
//!
//! ## Merging into the server
//!
//! `AdminState` is deliberately separate from the application's `AppState`; it
//! is only the three handles the admin surface needs:
//!
//! ```ignore
//! let admin = localwayback_admin::AdminState::new(
//!     state.pool.clone(), state.jobs.clone(), Some(state.router.clone()));
//! let app = app.merge(localwayback_admin::router(admin));
//! ```
//!
//! The admin crate never renders HTML. The UI crate builds the same state and
//! shares it through axum's `FromRef` composition.

use std::sync::Arc;

use localwayback_core::config::AdminConfig;
use localwayback_core::jobs::JobQueue;
use localwayback_storage::StorageRouter;
use sqlx::SqlitePool;

/// Handles used by admin queries, commands and job handlers.
#[derive(Clone)]
pub struct AdminState {
    pub pool: SqlitePool,
    pub jobs: Option<Arc<JobQueue>>,
    pub storage: Option<Arc<StorageRouter>>,
    pub enabled: bool,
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
        })
    }

    /// Override the `admin.enabled` flag.
    pub fn with_enabled(self: Arc<Self>, enabled: bool) -> Arc<Self> {
        let mut inner = (*self).clone();
        inner.enabled = enabled;
        Arc::new(inner)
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
