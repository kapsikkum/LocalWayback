//! Owned records and value types for the torrent tables.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::TorrentError;
use localwayback_core::db::DbBool;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadPolicy {
    Metadata,
    Files,
    All,
}

impl DownloadPolicy {
    pub const ALL: &'static [Self] = &[Self::Metadata, Self::Files, Self::All];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Metadata => "metadata",
            Self::Files => "files",
            Self::All => "all",
        }
    }
}

impl fmt::Display for DownloadPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DownloadPolicy {
    type Err = TorrentError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim() {
            "metadata" => Ok(Self::Metadata),
            "files" => Ok(Self::Files),
            "all" => Ok(Self::All),
            other => Err(TorrentError::Invalid(format!(
                "unknown download policy {other:?}; expected metadata, files or all"
            ))),
        }
    }
}

/// Where an imported `.torrent` came from.
#[derive(Debug, Clone)]
pub struct SourceSpec {
    /// `torrents.source` spellings from §10.2.
    pub source: String,
    /// `torrent_sources.kind` spelling.
    pub source_kind: String,
    /// Human/audit reference: IA identifier, path, URL or magnet.
    pub source_ref: String,
}

impl SourceSpec {
    pub fn upload(filename: impl Into<String>) -> Self {
        Self {
            source: "upload".to_string(),
            source_kind: "torrent_file".to_string(),
            source_ref: filename.into(),
        }
    }

    pub fn magnet(uri: impl Into<String>) -> Self {
        Self {
            source: "magnet".to_string(),
            source_kind: "magnet".to_string(),
            source_ref: uri.into(),
        }
    }

    pub fn ia(identifier: &str) -> Self {
        Self {
            source: "ia_torrent".to_string(),
            source_kind: "ia_item".to_string(),
            source_ref: format!("archive.org/details/{identifier}"),
        }
    }

    pub fn url(url: impl Into<String>) -> Self {
        Self {
            source: "url".to_string(),
            source_kind: "url".to_string(),
            source_ref: url.into(),
        }
    }

    pub fn dht(info_hash: &str) -> Self {
        Self {
            source: "dht".to_string(),
            source_kind: "dht".to_string(),
            source_ref: info_hash.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedFile {
    pub idx: i64,
    pub path: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedTracker {
    pub url: String,
    pub tier: i64,
    pub kind: String,
}

/// A validated torrent index. No bytes have been fetched.
#[derive(Debug, Clone)]
pub struct ParsedTorrent {
    pub info_hash: String,
    pub info_hash_v2: Option<String>,
    pub name: String,
    pub total_bytes: u64,
    pub piece_length: Option<i64>,
    pub files: Vec<ParsedFile>,
    pub trackers: Vec<ParsedTracker>,
    pub webseeds: Vec<String>,
    pub comment: Option<String>,
    pub created_by: Option<String>,
    /// Unix milliseconds.
    pub creation_date: Option<i64>,
    pub private: bool,
    pub is_hybrid: bool,
    pub kind: String,
}

impl ParsedTorrent {
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    pub fn magnet(&self) -> String {
        let mut out = String::from("magnet:?");
        if !self.info_hash.is_empty() && self.info_hash.len() == 40 {
            out.push_str("xt=urn:btih:");
            out.push_str(&self.info_hash);
        } else if let Some(v2) = &self.info_hash_v2 {
            out.push_str("xt=urn:btmh:1220");
            out.push_str(v2);
        }
        out.push_str("&dn=");
        out.push_str(&percent_encode(&self.name));
        for tracker in &self.trackers {
            out.push_str("&tr=");
            out.push_str(&percent_encode(&tracker.url));
        }
        for webseed in &self.webseeds {
            out.push_str("&ws=");
            out.push_str(&percent_encode(webseed));
        }
        out
    }
}

fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push_str(&format!("{byte:02X}"));
        }
    }
    out
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct TorrentRecord {
    pub info_hash: String,
    pub info_hash_v2: Option<String>,
    pub name: String,
    pub total_bytes: i64,
    pub piece_length: Option<i64>,
    pub file_count: i64,
    pub torrent_blob_hash: Option<String>,
    pub magnet: Option<String>,
    pub comment: Option<String>,
    pub created_by: Option<String>,
    pub creation_date: Option<i64>,
    pub private: DbBool,
    pub is_hybrid: DbBool,
    pub state: String,
    pub download_policy: String,
    pub source: String,
    pub source_ref: Option<String>,
    pub kind: String,
    pub first_seen_at: i64,
    pub last_seen_at: i64,
    pub indexed_at: Option<i64>,
    pub availability_pct: f64,
    pub bytes_held: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

impl TorrentRecord {
    pub fn display_hash(&self) -> &str {
        &self.info_hash
    }
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct TorrentFileRecord {
    pub info_hash: String,
    pub idx: i64,
    pub path: String,
    pub size_bytes: i64,
    pub blob_hash: Option<String>,
    pub state: String,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct TorrentTrackerRecord {
    pub info_hash: String,
    pub url: String,
    pub tier: i64,
    pub kind: String,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct TorrentWebseedRecord {
    pub info_hash: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct TorrentSourceRecord {
    pub id: String,
    pub kind: String,
    pub value: String,
    pub policy: String,
    pub include_json: Option<String>,
    pub enabled: DbBool,
    pub created_at: i64,
    pub last_run_at: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct TorrentFilter {
    pub source: Option<String>,
    pub state: Option<String>,
    pub kind: Option<String>,
    /// `small` (<1 GiB), `medium` (1–10 GiB), `large` (10–100 GiB), `huge`.
    pub size: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TorrentDetail {
    pub torrent: TorrentRecord,
    pub files: Vec<TorrentFileRecord>,
    pub trackers: Vec<TorrentTrackerRecord>,
    pub webseeds: Vec<TorrentWebseedRecord>,
    pub sources: Vec<TorrentSourceRecord>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TorrentIngestResult {
    pub info_hash: String,
    pub info_hash_v2: Option<String>,
    pub name: String,
    pub state: String,
    pub file_count: i64,
    pub total_bytes: i64,
    pub torrent_blob_hash: Option<String>,
    pub item_id: Option<String>,
    pub deduplicated: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct TorrentCounts {
    pub torrents: i64,
    pub indexed: i64,
    pub total_bytes: i64,
    pub bytes_held: i64,
    pub with_files: i64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct TorrentFacets {
    pub sources: Vec<(String, i64)>,
    pub states: Vec<(String, i64)>,
    pub kinds: Vec<(String, i64)>,
}
