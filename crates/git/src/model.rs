//! Persisted git records and provider payload shapes.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct GitSourceRecord {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub base_url: Option<String>,
    pub token_secret_ref: Option<String>,
    pub include_json: String,
    pub options_json: String,
    pub enabled: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct GitRepoRecord {
    pub id: String,
    pub source_id: String,
    pub source_name: String,
    pub source_kind: String,
    pub owner: String,
    pub name: String,
    pub default_branch: Option<String>,
    pub upstream_url: String,
    pub mirrored_bare_key: Option<String>,
    pub last_fetch_at: Option<i64>,
    pub last_commit_sha: Option<String>,
    pub etag: Option<String>,
    pub stars: Option<i64>,
    pub forks: Option<i64>,
    pub license: Option<String>,
    pub description: Option<String>,
    pub archived: i64,
    pub visibility: Option<String>,
    pub deleted_upstream: i64,
    pub consecutive_failures: i64,
    pub last_error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct GitSnapshotRecord {
    pub id: String,
    pub repo_id: String,
    pub taken_at: i64,
    pub head_sha: String,
    pub refs_json: String,
    pub pack_blob_hashes_json: String,
    pub bundle_blob_hash: Option<String>,
    pub size_bytes: i64,
    pub rewritten_history: i64,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct GitThreadRecord {
    pub id: String,
    pub repo_id: String,
    pub kind: String,
    pub number: i64,
    pub external_id: Option<String>,
    pub title: String,
    pub body_md: Option<String>,
    pub body_html_snapshot: Option<String>,
    pub state: Option<String>,
    pub author: Option<String>,
    pub labels_json: String,
    pub milestone: Option<String>,
    pub created_at_upstream: Option<i64>,
    pub updated_at_upstream: Option<i64>,
    pub closed_at_upstream: Option<i64>,
    pub snapshot_at: i64,
    pub raw_json: Option<String>,
    pub vanished_upstream: i64,
    pub deleted_upstream: i64,
    pub comment_count: i64,
    pub last_synced_at: Option<i64>,
    pub etag: Option<String>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct GitThreadEventRecord {
    pub id: String,
    pub thread_id: String,
    pub kind: String,
    pub source_key: String,
    pub author: Option<String>,
    pub body_md: Option<String>,
    pub body_html_snapshot: Option<String>,
    pub meta_json: Option<String>,
    pub created_at_upstream: Option<i64>,
    pub snapshot_at: i64,
    pub ordinal: i64,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct GitAttachmentRecord {
    pub id: String,
    pub thread_id: String,
    pub event_id: Option<String>,
    pub filename: String,
    pub blob_hash: Option<String>,
    pub original_url: String,
    pub size_bytes: Option<i64>,
    pub status: String,
    pub skip_reason: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Default, sqlx::FromRow)]
pub struct GitSyncState {
    pub etag: Option<String>,
    pub last_synced_at: Option<i64>,
    pub cursor: Option<String>,
    pub last_status: Option<String>,
    pub last_error: Option<String>,
    pub rate_limit_json: Option<String>,
}

/// A parsed GitHub issue/PR list item or comment.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ParsedThread {
    pub number: i64,
    pub external_id: Option<String>,
    pub kind: String,
    pub title: String,
    pub body: Option<String>,
    pub state: Option<String>,
    pub author: Option<String>,
    pub labels: Vec<String>,
    pub milestone: Option<String>,
    pub created_at: Option<i64>,
    pub updated_at: Option<i64>,
    pub closed_at: Option<i64>,
    pub comment_count: i64,
    pub raw: serde_json::Value,
}

#[derive(Debug, Clone, Default)]
pub struct ParsedComment {
    pub external_id: String,
    pub author: Option<String>,
    pub body: Option<String>,
    pub created_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RateLimit {
    pub limit: Option<i64>,
    pub remaining: Option<i64>,
    pub reset_at: Option<i64>,
}

impl RateLimit {
    pub fn to_json(self) -> serde_json::Value {
        serde_json::json!({
            "limit": self.limit,
            "remaining": self.remaining,
            "reset_at": self.reset_at,
        })
    }
}

#[derive(Debug, Clone)]
pub struct SnapshotOutcome {
    pub snapshot_id: Option<String>,
    pub head_sha: String,
    pub changed: bool,
    pub bundle_blob_hash: Option<String>,
    pub size_bytes: u64,
    pub refs: serde_json::Value,
}

#[derive(Debug, Clone, Default)]
pub struct ThreadSyncOutcome {
    pub fetched: usize,
    pub updated: usize,
    pub vanished: usize,
    pub attachments_archived: usize,
    pub attachments_skipped: usize,
    pub not_modified: bool,
    pub next_cursor: Option<String>,
    /// Why nothing was fetched when that is an expected, non-failing outcome
    /// (feature off, no token, GraphQL refused, discussions disabled upstream).
    pub skipped: Option<String>,
}

/// Result of mirroring `<owner>/<repo>.wiki.git`. `available = false` means the
/// upstream has no wiki (or it could not be reached); that is recorded in
/// `git_sync_state` and never fails the repository sync.
#[derive(Debug, Clone, Default)]
pub struct WikiSyncOutcome {
    pub available: bool,
    pub pages: usize,
    pub updated: usize,
    pub vanished: usize,
    pub missing_reason: Option<String>,
}

/// A deterministic positive 63-bit number for a name. Used where the provider
/// has no stable local ordinal (wiki pages) and as a release-id fallback.
pub fn stable_local_number(text: &str) -> i64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let positive = hash & 0x7fff_ffff_ffff_ffff;
    if positive == 0 { 1 } else { positive as i64 }
}

/// A URL-safe, case-insensitive slug for a wiki page name.
pub fn wiki_slug(name: &str) -> String {
    let mut slug = String::new();
    let mut pending_dash = false;
    for ch in name.chars().flat_map(char::to_lowercase) {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' {
            if pending_dash && !slug.is_empty() {
                slug.push('-');
            }
            pending_dash = false;
            slug.push(ch);
        } else {
            pending_dash = true;
        }
    }
    slug
}
