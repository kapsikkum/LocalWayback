//! Internet Archive ingest, Wayback capture indexing and replay.
//!
//! Scope: IA item metadata + file downloads with published-checksum
//! verification, CDX capture import with payload blobs, a minimal WARC
//! indexer, and the payload extraction/URL rewriting used by `/web` replay.
//! WARC writing is still deliberately absent.

pub mod canonical;
pub mod checksums;
pub mod client;
pub mod error;
pub mod jobs;
pub mod model;
pub mod replay;
pub mod repo;
pub mod service;
pub mod warc;

pub use canonical::{url_key, url_key_variants};
pub use client::{CdxQuery, CdxRow, IaClient, IaClientConfig, ensure_public_url};
pub use error::{IaError, Result};
pub use jobs::{IA_CDX_INGEST, IA_ITEM_INGEST, WARC_INDEX, register_ia_jobs};
pub use model::{FileFilter, IaPlan, ItemMapping};
pub use replay::{
    NearestRelation, REPLAY_TOKEN_TTL_SECS, ReplayPayload, ReplayShim, RewriteConfig,
    capture_by_line, charset_from_content_type, decode_css, decode_html, http_date,
    mint_replay_token, nearest_relation, replay_path, replay_path_with_prefix, rewrite_css,
    rewrite_css_with_prefix, rewrite_html, rewrite_html_stream, rewrite_html_stream_with_config,
    rewrite_html_with_config, rewrite_redirect_location, rewrite_srcset,
    rewrite_srcset_with_prefix, rewrite_url, rewrite_url_with_prefix, sanitize_headers,
    verify_replay_token,
};
pub use repo::{CaptureRecord, NewCapture};
pub use service::{
    CdxReport, CdxRequest, FileOutcome, IaService, ItemReport, ItemRequest, WarcReport,
};
pub use warc::validate_file as validate_warc_file;
