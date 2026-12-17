//! LocalWayback HTTP server (Phase 1: health, readiness, metrics).

pub mod api;
pub mod app;
pub mod auth;

pub use api::ApiError;
pub use app::{ServeSettings, build_app, build_replay_app, serve};
pub use auth::AuthPrincipal;
pub use localwayback_app::{AppState, Metrics};

/// Errors returned while starting or running the HTTP server.
#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("could not bind {addr}: {source}")]
    Bind {
        addr: String,
        source: std::io::Error,
    },

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, ServerError>;
