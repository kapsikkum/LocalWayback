//! LocalWayback preview and derivative engine.
//!
//! Turns a content blob into cached derivative files and metadata. No HTTP and
//! no database: the server owns streaming, policy and persistence.
//!
//! See `docs/PREVIEWS.md` for the contract and the cache layout.

pub mod config;
pub mod error;
pub mod input;
pub mod kind;
pub mod previewers;
pub mod service;
pub mod sidecar;

pub use config::{ArchiveLimits, PreviewConfig, Timeouts, ToolPaths};
pub use error::{PreviewError, Result};
pub use input::{BlobReader, StagedInput};
pub use kind::{Kind, api_kind, primary_for_media, text_candidates};
pub use service::{DerivativeRecord, PreviewRequest, PreviewService, Previewer};
