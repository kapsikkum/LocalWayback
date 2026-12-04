//! PAR2-style parity for critical blobs (§6.5).
//!
//! Reed–Solomon parity shards are written as ordinary blobs, so a lost or
//! corrupt blob can be reconstructed from a quorum of shards without a second
//! storage tier. Off by default: parity costs CPU and disk, and it never
//! replaces the source blob or overrides replica health.

pub mod error;
pub mod jobs;
pub mod rs;
pub mod service;
pub mod shards;

pub use error::{ParityError, Result};
pub use jobs::{
    PARITY_CREATE, PARITY_REPAIR, PARITY_VERIFY, ParityCreateHandler, ParityRepairHandler,
    ParityVerifyHandler, register_parity_jobs,
};
pub use rs::{MAX_SHARDS, RsCode, RsError};
pub use service::{
    CreateOutcome, CreateRequest, DeleteReport, ParityPlan, ParityService, RepairReport,
    SHARD_PLACEMENT, ShardStatus, VerifyReport,
};
