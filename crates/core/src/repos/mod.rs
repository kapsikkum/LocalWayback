//! Repository layer: typed queries over the SQL schema.
//!
//! Each module is a set of free functions taking a `SqlitePool`, so callers do
//! not have to thread a repository struct through every layer. Connections are
//! pooled; transactions are used only where atomicity matters.

pub mod audit;
pub mod blobs;
pub mod collections;
pub mod items;
pub mod replicas;
pub mod tags;
pub mod tiers;
pub mod users;

pub use blobs::{BlobRecord, NewBlob};
pub use collections::CollectionRecord;
pub use items::{ItemRecord, NewItem, OriginCheckRecord};
pub use replicas::{EvictionCandidate, ReadCandidate, ReplicaRecord};
pub use tiers::TierRecord;
pub use users::UserRecord;
