//! Domain enums and value types.
//!
//! Database columns store these as `TEXT`; the enums are the single source of
//! truth for the accepted spellings.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::CoreError;

macro_rules! string_enum {
    (
        $(#[$meta:meta])*
        $name:ident {
            $( $(#[$vmeta:meta])* $variant:ident => $text:literal ),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name {
            $( $(#[$vmeta])* $variant ),+
        }

        impl $name {
            /// Stable database/API spelling.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text),+
                }
            }

            /// Every variant, in declaration order.
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = CoreError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                match value {
                    $($text => Ok(Self::$variant),)+
                    other => Err(CoreError::InvalidInput(format!(
                        "unknown {} value {other:?}; expected one of: {}",
                        stringify!($name),
                        Self::ALL.iter().map(|v| v.as_str()).collect::<Vec<_>>().join(", ")
                    ))),
                }
            }
        }
    };
}

string_enum! {
    /// Where the bytes came from (§2.4). Set at ingest, immutable.
    Origin {
        Upload => "upload",
        FolderImport => "folder_import",
        IaItem => "ia_item",
        IaWayback => "ia_wayback",
        IaCdx => "ia_cdx",
        Crawl => "crawl",
        WarcImport => "warc_import",
        Git => "git",
        Torrent => "torrent",
        Manual => "manual",
    }
}

string_enum! {
    /// Outcome of comparing upstream published checksums with what we stored.
    OriginVerified {
        Verified => "verified",
        Mismatch => "mismatch",
        NotPublished => "not_published",
        NotChecked => "not_checked",
    }
}

string_enum! {
    /// Coarse media classification used for placement and previews.
    MediaKind {
        Image => "image",
        Video => "video",
        Audio => "audio",
        Document => "document",
        Text => "text",
        Code => "code",
        Archive => "archive",
        Warc => "warc",
        Webpage => "webpage",
        Dataset => "dataset",
        Software => "software",
        Other => "other",
    }
}

string_enum! {
    /// State of a blob copy on one storage tier.
    ReplicaState {
        Pending => "pending",
        Writing => "writing",
        Present => "present",
        Verifying => "verifying",
        Evicting => "evicting",
        Corrupt => "corrupt",
        Missing => "missing",
    }
}

string_enum! {
    /// Lifecycle of a durable job.
    JobStatus {
        Queued => "queued",
        Running => "running",
        Succeeded => "succeeded",
        Failed => "failed",
        Cancelled => "cancelled",
        Dead => "dead",
    }
}

string_enum! {
    /// Lifecycle of a PAR2-style parity set (§6.5).
    ///
    /// `failed` means more shards are missing than the parity shards can
    /// reconstruct; it never implies the source blob is unhealthy.
    ParityState {
        Creating => "creating",
        Ready => "ready",
        Degraded => "degraded",
        Repairing => "repairing",
        Failed => "failed",
    }
}

impl ParityState {
    /// True while a set cannot yet be used for repair.
    pub const fn is_incomplete(self) -> bool {
        matches!(self, Self::Creating | Self::Repairing)
    }

    /// True when at least one shard is missing or corrupt.
    pub const fn needs_attention(self) -> bool {
        matches!(self, Self::Degraded | Self::Failed)
    }
}

string_enum! {
    /// Operational role of a storage tier.
    TierRole {
        Hot => "hot",
        Warm => "warm",
        Cold => "cold",
        Archive => "archive",
    }
}

string_enum! {
    /// Who may read an item.
    Visibility {
        Public => "public",
        Unlisted => "unlisted",
        Private => "private",
    }
}

string_enum! {
    /// How a write is spread across tiers (§6.4).
    PlacementMode {
        /// Durable on the hot target, replicate asynchronously.
        HotThenReplicate => "hot_then_replicate",
        /// Write every required target concurrently.
        SimultaneousFanout => "simultaneous_fanout",
        /// Skip the hot tier entirely.
        DirectToTier => "direct_to_tier",
    }
}

string_enum! {
    /// User permission level.
    UserRole {
        Admin => "admin",
        Curator => "curator",
        Uploader => "uploader",
        Viewer => "viewer",
    }
}

impl ReplicaState {
    /// True when the copy can serve reads.
    pub const fn is_readable(self) -> bool {
        matches!(self, Self::Present | Self::Verifying)
    }
}

impl JobStatus {
    /// True when no worker will touch the job again without operator action.
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Cancelled | Self::Dead
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_every_origin() {
        for origin in Origin::ALL {
            assert_eq!(origin.as_str().parse::<Origin>().ok(), Some(*origin));
        }
    }

    #[test]
    fn rejects_unknown_values_with_a_helpful_message() {
        let err = "nope".parse::<MediaKind>().err();
        let message = err.map(|e| e.to_string()).unwrap_or_default();
        assert!(message.contains("unknown MediaKind"));
        assert!(message.contains("image"));
    }

    #[test]
    fn placement_mode_serde_is_snake_case() {
        let parsed: PlacementMode =
            serde_json::from_str("\"hot_then_replicate\"").expect("valid mode");
        assert_eq!(parsed, PlacementMode::HotThenReplicate);
        assert_eq!(
            serde_json::to_string(&parsed).ok().as_deref(),
            Some("\"hot_then_replicate\"")
        );
    }
}
