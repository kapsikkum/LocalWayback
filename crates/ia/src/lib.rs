//! Internet Archive ingest, Wayback capture indexing and replay.
//!
//! Scope: IA item metadata + file downloads with published-checksum
//! verification, CDX capture import with payload blobs, a minimal WARC
//! indexer, and the payload extraction/URL rewriting used by `/web` replay.
//! WARC writing is still deliberately absent.

pub mod canonical;
pub mod capture_thumb;
pub mod checksums;
pub mod client;
pub mod error;
pub mod jobs;
pub mod model;
pub mod replay;
pub mod repo;
pub mod service;
pub mod warc;

pub use canonical::{prefix_range, url_key, url_key_variants};
pub use capture_thumb::{
    BackfillReport, HtmlHints, ThumbOutcome, backfill_capture_thumbs, backfill_capture_thumbs_page,
    capture_display_title, capture_thumb_url, host_url_key_prefix, is_html_mime, is_image_mime,
    parse_html_hints, process_capture_thumb, requeue_html_captures_for_host,
    requeue_html_captures_for_host_prefix, requeue_html_captures_for_source_ref,
    resolve_image_candidates,
};
pub use client::{CdxQuery, CdxRow, IaClient, IaClientConfig, ensure_public_url};
pub use error::{IaError, Result};
pub use jobs::{
    CAPTURE_THUMB, IA_CDX_INGEST, IA_ITEM_INGEST, WARC_INDEX, register_capture_thumb_job,
    register_ia_jobs,
};
pub use model::{FileFilter, IaPlan, ItemMapping};
pub use replay::{
    NearestRelation, ReplayPayload, capture_by_line, http_date, nearest_relation, replay_path,
    rewrite_css, rewrite_html, rewrite_srcset, rewrite_url, sanitize_headers,
};
pub use repo::{CaptureRecord, NewCapture};
pub use service::{
    CdxReport, CdxRequest, FileOutcome, IaService, ItemReport, ItemRequest, WarcReport,
};
pub use warc::validate_file as validate_warc_file;
