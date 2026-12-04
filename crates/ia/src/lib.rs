//! Internet Archive ingest and Wayback capture indexing.
//!
//! Scope today: IA item metadata + file downloads with published-checksum
//! verification, CDX capture import with payload blobs, and a minimal WARC
//! indexer. Replay and WARC writing are deliberately not implemented yet.

pub mod canonical;
pub mod checksums;
pub mod client;
pub mod error;
pub mod jobs;
pub mod model;
pub mod repo;
pub mod service;
pub mod warc;

pub use canonical::{url_key, url_key_variants};
pub use client::{CdxQuery, CdxRow, IaClient, IaClientConfig, ensure_public_url};
pub use error::{IaError, Result};
pub use jobs::{IA_CDX_INGEST, IA_ITEM_INGEST, WARC_INDEX, register_ia_jobs};
pub use model::{FileFilter, IaPlan, ItemMapping};
pub use repo::{CaptureRecord, NewCapture};
pub use service::{
    CdxReport, CdxRequest, FileOutcome, IaService, ItemReport, ItemRequest, WarcReport,
};
