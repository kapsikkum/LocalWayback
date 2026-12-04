//! Storage engine: backends, content-addressed keys, integrity helpers,
//! placement routing, read failover, replication and eviction.

pub mod backend;
pub mod error;
pub mod factory;
pub mod integrity;
pub mod jobs;
pub mod key;
pub mod local;
pub mod reconcile;
pub mod router;
#[cfg(feature = "s3")]
pub mod s3;

pub use backend::{
    BackendCaps, BlobReader, ByteRange, LatencyClass, ObjectMeta, ObjectStream, PutReceipt,
    StorageBackend,
};
pub use error::{Result, StorageError};
pub use factory::BackendFactory;
pub use key::{blob_key, validate_key, validate_prefix};
pub use reconcile::{ReconcileReport, reconcile_tier};
pub use router::{
    BlobMeta, EvictionReport, PlacementOutcome, PlacementReceipt, PurgeReport, ReadinessReport,
    StorageRouter, TierProbeReport,
};
