//! Ingest pipeline: detection, filename sanitisation, resumable uploads,
//! folder import and transactional item creation.

pub mod detect;
pub mod error;
pub mod import;
pub mod jobs;
pub mod sanitize;
pub mod service;

pub use detect::{Detected, detect};
pub use error::{IngestError, Result};
pub use import::{ImportOptions, ImportReport, import_dir};
pub use sanitize::{SanitizedFilename, sanitize_filename};
pub use service::{
    AppendResult, CompletedUpload, ContentRange, CreateUploadRequest, IngestOutcome, IngestRequest,
    IngestService, SweepReport, UploadActor, UploadCreated, parse_content_range,
};
