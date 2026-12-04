//! Export pipeline: BagIt 1.0 bags, streamed JSONL metadata and the
//! `export_build` job handler.
//!
//! The crate is deliberately storage-agnostic beyond the `StorageRouter` read
//! API: payload bytes are copied with bounded buffers, hashed while they are
//! written, and only committed to `<data>/exports/<id>/` after success.

pub mod build;
pub mod error;
pub mod items;
pub mod jobs;
pub mod repo;
pub mod scope;
pub mod service;
pub mod tar;

pub use error::{ExportError, Result};
pub use jobs::register_export_jobs;
pub use repo::ExportRecord;
pub use scope::{BuildOptions, BuildStats, ExportEstimate, ExportFormat, ExportScope, state};
pub use service::{EXPORT_BUILD, ExportBuildHandler, ExportService, download_name};
