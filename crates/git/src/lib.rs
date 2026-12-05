//! Git and issue/PR archival.
//!
//! A bare mirror lives under the data directory, a bundle is stored through the
//! normal blob router on every changed head, and GitHub threads become ordered
//! rows with raw provider payloads kept verbatim.

pub mod browse;
pub mod error;
pub mod github;
pub mod jobs;
pub mod mirror;
pub mod model;
pub mod policy;
pub mod service;
pub mod store;

pub use error::{GitError, Result};
pub use mirror::DirNode;
pub use model::{
    GitAttachmentRecord, GitRepoRecord, GitSnapshotRecord, GitSourceRecord, GitThreadEventRecord,
    GitThreadRecord, SnapshotOutcome, ThreadSyncOutcome, WikiSyncOutcome, stable_local_number,
    wiki_slug,
};
pub use policy::GitPolicy;
pub use service::{
    FileView, GitService, GitSettings, looks_like_git_repo_url, parse_repo_url,
    parse_repo_url_with, wiki_upstream_url,
};
