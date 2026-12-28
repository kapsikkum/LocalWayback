//! The polite crawler (§8.5).
//!
//! Layering, bottom up:
//!
//! * [`canonical`] — one URL identity shared with replay.
//! * [`scope`] — the declared boundary of a seed.
//! * [`ssrf`] — resolve once, validate, pin the IP.
//! * [`robots`] — longest-match robots.txt parsing.
//! * [`politeness`] — per-host gate, token bucket, circuit breaker.
//! * [`fetch`] — manual redirects, conditional GET, byte-faithful bodies.
//! * [`warc`] — WARC/1.1 writer, gzip member per record.
//! * [`frontier`] — durable, crash-resumable work list.
//! * [`schedule`] — the cron subset behind watch seeds.
//! * [`service`] — seed expansion, batch execution, budgets, manifests.
//!
//! The crate never executes JavaScript, never follows an out-of-scope link and
//! never bypasses robots.txt. It is disabled by default (`[crawl] enabled`).

pub mod budget;
pub mod canonical;
pub mod error;
pub mod explain;
pub mod extract;
pub mod fetch;
pub mod frontier;
pub mod jobs;
pub mod manifest;
pub mod model;
pub mod politeness;
pub mod quality;
pub mod repo;
pub mod robots;
pub mod robots_cache;
pub mod schedule;
pub mod scope;
pub mod service;
pub mod ssrf;
pub mod traps;
pub mod warc;
pub mod window;

pub use canonical::{Canonical, Canonicalizer};
pub use error::{CrawlError, Result};
pub use fetch::{FetchClient, FetchOutcome, FetchRequest, HopResponse, HttpFetcher};
pub use frontier::Frontier;
pub use jobs::{CRAWL_ROBOTS_REFRESH, CRAWL_RUN, CRAWL_SEED_EXPAND, register_crawl_jobs};
pub use model::{
    BudgetStop, CrawlCounters, CrawlRun, FrontierState, HostState, RunStatus, Seed, SeedKind,
    StopReason, UrlState,
};
pub use schedule::Schedule;
pub use scope::{MatchKind, OverwritePolicy, Scope};
pub use service::{
    BatchReport, CaptureReach, CrawlService, DryRunReport, DueRun, ExpandReport, NewSeed,
    RunSummary, SeedEntry, StatusReport, UrlSeedOutcome, UrlSeedRunState, WatchSchedule,
    spawn_scheduler,
};
pub use warc::{RecordedRequest, RecordedResponse, WarcSink};

/// Stable WARC/TLS/HTTP constants shared by the writer and tests.
pub const SOFTWARE_NAME: &str = concat!("LocalWayback/", env!("CARGO_PKG_VERSION"));
