//! Torrent metadata archival: bencode parsing, validation and the `torrents`
//! repository surface.
//!
//! Metadata is archived without fetching payloads. The optional `dht` module
//! observes public swarms and fetches only the info dictionary; payload fetch
//! and seeding remain outside this crate.

pub mod bencode;
pub mod dht;
pub mod error;
pub mod gate;
pub mod magnet;
pub mod model;
pub mod parse;
pub mod repo;
pub mod service;

pub use dht::jobs::{DHT_CRAWL, DHT_METADATA_FETCH, TORRENT_INGEST, register_dht_jobs};
pub use dht::service::DhtService;
pub use error::{Result, TorrentError};
pub use gate::{TorrentsStatus, effective_dht, effective_torrents};
pub use magnet::{MagnetMetadata, parse_magnet};
pub use model::{
    DownloadPolicy, ParsedTorrent, SourceSpec, TorrentDetail, TorrentFileRecord, TorrentFilter,
    TorrentIngestResult, TorrentRecord, TorrentSourceRecord, TorrentTrackerRecord,
    TorrentWebseedRecord,
};
pub use parse::{MAX_TORRENT_BYTES, parse_torrent};
pub use service::TorrentService;
