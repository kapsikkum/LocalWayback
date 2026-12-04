//! LocalWayback admin core.
//!
//! A library-only crate: typed queries, idempotent commands, an axum JSON
//! router and the `doctor` / `blob_verify` job handlers. It renders no HTML; the
//! server-rendered console imports these queries from `localwayback-ui`.

pub mod api;
pub mod backups;
pub mod commands;
pub mod config;
pub mod crawl;
pub mod error;
pub mod jobs;
pub mod logs;
pub mod queries;
pub mod state;
pub mod takedowns;
pub mod users;
pub use api::router;
pub use error::{AdminError, Result};
pub use jobs::register_admin_jobs;
pub use logs::{LogBuffer, LogFilter, LogLayer};
pub use state::{Actor, AdminState, SINGLE_OPERATOR};
