//! LocalWayback admin core.
//!
//! A library-only crate: typed queries, idempotent commands, an axum JSON
//! router and the `doctor` / `blob_verify` job handlers. It renders no HTML; the
//! server-rendered console imports these queries from `localwayback-ui`.

pub mod api;
pub mod commands;
pub mod error;
pub mod jobs;
pub mod queries;
pub mod state;

pub use api::router;
pub use error::{AdminError, Result};
pub use jobs::register_admin_jobs;
pub use state::AdminState;
