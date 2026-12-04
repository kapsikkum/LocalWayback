//! Typed failures for the parity engine.
//!
//! Messages are operator-facing: they state which configuration or invariant
//! stopped the operation and never include file paths or credentials.

use localwayback_core::CoreError;
use localwayback_storage::StorageError;

pub type Result<T> = std::result::Result<T, ParityError>;

#[derive(Debug, thiserror::Error)]
pub enum ParityError {
    #[error("parity is disabled (parity.enabled = false); no parity set was written")]
    Disabled,
    #[error("parity set or blob {0} was not found")]
    NotFound(String),
    #[error("invalid parity request: {0}")]
    Invalid(String),
    #[error(
        "blob is {size} bytes, above parity.max_blob_bytes ({limit} bytes); \
         create parity for a smaller blob or raise the cap"
    )]
    TooLarge { size: u64, limit: u64 },
    #[error(
        "one shard of this blob would be {shard} bytes, above \
         parity.shard_max_bytes ({limit} bytes)"
    )]
    ShardTooLarge { shard: u64, limit: u64 },
    #[error("{lost} shard(s) are lost; this set carries parity for {parity}")]
    TooManyLosses { lost: usize, parity: usize },
    #[error("only {have} shard(s) survive; {need} are needed to reconstruct")]
    InsufficientShards { have: usize, need: usize },
    #[error("parity set {0} is inconsistent: {1}")]
    Inconsistent(String, String),
    #[error("parity set is still {0}; let creation finish first")]
    Incomplete(String),
    #[error(transparent)]
    Core(#[from] CoreError),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

impl ParityError {
    /// True when re-running the same operation later might succeed.
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Storage(_) | Self::Io(_))
    }
}
