//! Database rows and small value types for the crawler.
//!
//! Timestamps are epoch milliseconds (D001). Status strings match PLAN §5.3.

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::{CrawlError, Result};

macro_rules! crawl_enum {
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
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text),+
                }
            }

            pub const ALL: &'static [Self] = &[$(Self::$variant),+];
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = CrawlError;

            fn from_str(value: &str) -> Result<Self> {
                match value {
                    $($text => Ok(Self::$variant),)+
                    other => Err(CrawlError::Invalid(format!(
                        "unknown {} value {other:?}; expected one of: {}",
                        stringify!($name),
                        Self::ALL.iter().map(|v| v.as_str()).collect::<Vec<_>>().join(", ")
                    ))),
                }
            }
        }
    };
}

crawl_enum! {
    /// Seed entry point kinds (PLAN §8.5.1).
    SeedKind {
        Url => "url",
        Sitemap => "sitemap",
        Feed => "feed",
        IaCdx => "ia_cdx",
        Warc => "warc",
        Manifest => "manifest",
        LocalList => "local_list",
    }
}

crawl_enum! {
    /// Run lifecycle: queued|running|paused|done|aborted|failed.
    RunStatus {
        Queued => "queued",
        Running => "running",
        Paused => "paused",
        Done => "done",
        Aborted => "aborted",
        Failed => "failed",
    }
}

crawl_enum! {
    /// Frontier URL lifecycle.
    FrontierState {
        Queued => "queued",
        Inflight => "inflight",
        Done => "done",
        Skipped => "skipped",
        Failed => "failed",
    }
}

crawl_enum! {
    /// Why a run stopped early. `None` means it simply ran out of work.
    StopReason {
        BudgetPages => "budget_pages",
        BudgetBytes => "budget_bytes",
        BudgetTime => "budget_time",
        KillSwitch => "kill_switch",
        HostCircuit => "host_circuit",
        RobotsBlocked => "robots_blocked",
        Error => "error",
        Cancelled => "cancelled",
    }
}

impl StopReason {
    /// True when the stop is an expected budget outcome, not a failure.
    pub fn is_clean(self) -> bool {
        matches!(
            self,
            StopReason::BudgetPages
                | StopReason::BudgetBytes
                | StopReason::BudgetTime
                | StopReason::Cancelled
                | StopReason::KillSwitch
        )
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Seed {
    pub id: String,
    pub name: String,
    pub kind: SeedKind,
    pub entry_json: String,
    pub scope_json: String,
    pub schedule_cron: Option<String>,
    pub enabled: bool,
    pub paused: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_run_at: Option<i64>,
    pub last_run_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CrawlRun {
    pub id: String,
    pub seed_id: Option<String>,
    pub job_id: Option<String>,
    pub status: RunStatus,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub counters_json: String,
    pub stopped_reason: Option<String>,
    pub dry_run: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Frontier priority of a page's own parts. They are claimed before further
/// pages, so a run that stops early still leaves complete pages behind.
pub const ASSET_PRIORITY: i64 = 10;

impl FrontierEntry {
    pub fn is_asset(&self) -> bool {
        self.priority >= ASSET_PRIORITY
    }
}

impl CrawlRun {
    pub fn counters(&self) -> CrawlCounters {
        serde_json::from_str(&self.counters_json).unwrap_or_default()
    }

    pub fn stop_reason(&self) -> Option<StopReason> {
        self.stopped_reason
            .as_deref()
            .and_then(|value| value.parse().ok())
    }

    pub fn is_active(&self) -> bool {
        matches!(self.status, RunStatus::Queued | RunStatus::Running)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct CrawlCounters {
    pub fetched: u64,
    pub ok: u64,
    pub redirect: u64,
    pub not_modified: u64,
    pub not_found: u64,
    pub client_error: u64,
    pub server_error: u64,
    pub errors: u64,
    pub bytes: u64,
    pub new_captures: u64,
    pub revisits: u64,
    pub outlinks_queued: u64,
    pub skipped_scope: u64,
    pub skipped_traps: u64,
    pub skipped_robots: u64,
    pub skipped_archived: u64,
    pub skipped_revisit: u64,
    /// Pages finished, whatever the outcome. Pictures, styles and other parts
    /// of a page are counted in `assets_done`, not here.
    pub pages_done: u64,
    pub pages_failed: u64,
    pub assets_done: u64,
    /// Started by a person, so "captured recently" does not skip pages.
    pub manual: bool,
    /// The page limit was reached and the remaining pages were left out.
    pub page_limit_hit: bool,
    /// Why the run failed, for the run page.
    pub error: Option<String>,
    /// Fetched pages per host, persisted so a per-run host cap survives batches.
    pub host_pages: HashMap<String, u64>,
    /// WARC items produced by this run (segments).
    pub warc_items: Vec<String>,
    pub manifest_item_id: Option<String>,
    pub current_url: Option<String>,
    pub frontier_remaining: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct FrontierEntry {
    pub run_id: String,
    pub url: String,
    pub url_key: String,
    pub depth: u32,
    pub parent_url: Option<String>,
    pub priority: i64,
    pub state: FrontierState,
    pub attempts: i64,
    pub last_error: Option<String>,
    pub scheduled_at: Option<i64>,
    pub completed_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct HostState {
    pub host: String,
    pub robots_json: Option<String>,
    pub robots_etag: Option<String>,
    pub robots_fetched_at: Option<i64>,
    pub robots_status: Option<String>,
    pub robots_sitemaps_json: Option<String>,
    pub crawl_delay_ms: Option<i64>,
    pub last_contact_at: Option<i64>,
    pub consecutive_failures: i64,
    pub rate_429: i64,
    pub circuit_open_until: Option<i64>,
    pub blocklisted: bool,
    pub bytes_today: i64,
    pub day_key: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct UrlState {
    pub url_key: String,
    pub host: Option<String>,
    pub last_status: Option<i64>,
    pub last_capture_ts: Option<String>,
    pub last_etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_digest: Option<String>,
    pub last_record_id: Option<String>,
    pub times_seen: i64,
    pub query_variants: i64,
    pub last_seen_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct BudgetStop {
    pub reason: StopReason,
    pub detail: String,
}

impl BudgetStop {
    pub fn new(reason: StopReason, detail: impl Into<String>) -> Self {
        Self {
            reason,
            detail: detail.into(),
        }
    }
}

impl fmt::Display for BudgetStop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.reason, self.detail)
    }
}
