//! Mainline DHT discovery (§10.6). Observation only: no payload fetch, no
//! seeding. The crawler is gated by `[torrents] dht_enabled` and a recorded
//! DHT acknowledgement in `schema_meta`.

pub mod codec;
pub mod filter;
pub mod jobs;
pub mod metadata;
pub mod node;
pub mod repo;
pub mod service;

pub use jobs::{DHT_CRAWL, DHT_METADATA_FETCH, TORRENT_INGEST, register_dht_jobs};
pub use service::{CrawlReport, DhtService, MetadataReport};
