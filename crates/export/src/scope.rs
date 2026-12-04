//! Export scope and format types shared by the API, UI and CLI.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::ExportError;

/// What an export contains.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExportScope {
    /// One item by ULID.
    Item { id: String },
    /// One collection by ULID or slug. Slugs are resolved before storage.
    Collection { id: String },
    /// Every visible item in the archive.
    Archive,
}

impl ExportScope {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Item { .. } => "item",
            Self::Collection { .. } => "collection",
            Self::Archive => "archive",
        }
    }

    pub fn id(&self) -> Option<&str> {
        match self {
            Self::Item { id } | Self::Collection { id } => Some(id),
            Self::Archive => None,
        }
    }

    /// Stable label used in bag-info, filenames and the UI.
    pub fn label(&self) -> String {
        match self {
            Self::Item { id } => format!("item-{id}"),
            Self::Collection { id } => format!("collection-{id}"),
            Self::Archive => "archive".to_string(),
        }
    }

    /// `localwayback:<kind>:<id>` for `bag-info.txt` External-Identifier.
    pub fn external_identifier(&self) -> String {
        match self {
            Self::Item { id } => format!("localwayback:item:{id}"),
            Self::Collection { id } => format!("localwayback:collection:{id}"),
            Self::Archive => "localwayback:archive".to_string(),
        }
    }
}

/// Serialization format for an export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportFormat {
    Bagit,
    Jsonl,
}

impl ExportFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bagit => "bagit",
            Self::Jsonl => "jsonl",
        }
    }

    pub const fn file_extension(self) -> &'static str {
        match self {
            Self::Bagit => "tar",
            Self::Jsonl => "jsonl",
        }
    }

    pub const fn content_type(self) -> &'static str {
        match self {
            Self::Bagit => "application/x-tar",
            Self::Jsonl => "application/x-ndjson",
        }
    }
}

impl fmt::Display for ExportFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ExportFormat {
    type Err = ExportError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "bagit" => Ok(Self::Bagit),
            "jsonl" => Ok(Self::Jsonl),
            other => Err(ExportError::InvalidInput(format!(
                "unknown export format {other:?}; expected bagit or jsonl"
            ))),
        }
    }
}

/// Lifecycle states stored in `exports.state`.
pub mod state {
    pub const QUEUED: &str = "queued";
    pub const RUNNING: &str = "running";
    pub const SUCCEEDED: &str = "succeeded";
    pub const FAILED: &str = "failed";
    pub const CANCELLED: &str = "cancelled";
}

/// Size estimate for a scope, shown before an export starts.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct ExportEstimate {
    pub items: i64,
    pub bytes: i64,
}

/// Result of one completed build.
#[derive(Debug, Clone, Default)]
pub struct BuildStats {
    /// Items whose metadata was exported.
    pub items: u64,
    /// Payload bytes written (bag) or metadata bytes (jsonl).
    pub bytes: u64,
    /// Number of payload files in the bag.
    pub payload_files: u64,
    /// Digest of the artifact used as the download ETag.
    pub artifact_sha256: String,
    /// Instrumentation: number of blob reads performed.
    pub read_chunks: u64,
    /// Instrumentation: largest single read request served by the builder.
    pub max_read_bytes: u64,
}

/// Tunables for a build.
#[derive(Debug, Clone)]
pub struct BuildOptions {
    /// Value for `bag-info.txt` Source-Organization.
    pub source_organization: String,
    /// `YYYY-MM-DD`; defaults to the current UTC date.
    pub bagging_date: Option<String>,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            source_organization: "LocalWayback".to_string(),
            bagging_date: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_serde_round_trips() {
        let scope: ExportScope =
            serde_json::from_str(r#"{"kind":"collection","id":"small-web"}"#).expect("scope");
        assert_eq!(
            scope,
            ExportScope::Collection {
                id: "small-web".to_string()
            }
        );
        let archive: ExportScope = serde_json::from_str(r#"{"kind":"archive"}"#).expect("archive");
        assert_eq!(archive, ExportScope::Archive);
        assert_eq!(archive.external_identifier(), "localwayback:archive");
    }

    #[test]
    fn formats_parse_from_api_spelling() {
        assert_eq!(
            "bagit".parse::<ExportFormat>().ok(),
            Some(ExportFormat::Bagit)
        );
        assert_eq!(
            "jsonl".parse::<ExportFormat>().ok(),
            Some(ExportFormat::Jsonl)
        );
        assert!("warc".parse::<ExportFormat>().is_err());
    }
}
