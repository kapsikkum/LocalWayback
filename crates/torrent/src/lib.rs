//! Torrent metadata archival: bencode parsing, validation and the `torrents`
//! repository surface.
//!
//! The crate deliberately never talks to a swarm or the DHT. It archives the
//! `.torrent` file, its index and provenance; payload fetch, seeding and DHT
//! discovery live outside this crate.

pub mod bencode;
pub mod error;
pub mod magnet;
pub mod model;
pub mod parse;
pub mod repo;
pub mod service;

pub use error::{Result, TorrentError};
pub use magnet::{MagnetMetadata, parse_magnet};
pub use model::{
    DownloadPolicy, ParsedTorrent, SourceSpec, TorrentDetail, TorrentFileRecord, TorrentFilter,
    TorrentIngestResult, TorrentRecord, TorrentSourceRecord, TorrentTrackerRecord,
    TorrentWebseedRecord,
};
pub use parse::{MAX_TORRENT_BYTES, parse_torrent};
pub use service::TorrentService;
