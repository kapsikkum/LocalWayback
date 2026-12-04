//! Fixture data for the admin shard.
//!
//! Every screen is rendered from these rows so the templates exercise the same
//! loops and escaping they will use against real repository data. Replace the
//! `*_ROWS` constants with SQL queries at integration time; the struct shapes
//! are the contract the templates see.

use time::OffsetDateTime;

/// Small key/value pair used by replica grids, saved-search facets and the
/// config secrets list. A pair keeps the templates free of tuple syntax.
#[derive(Clone, Copy)]
pub struct Pair {
    pub k: &'static str,
    pub v: &'static str,
}

pub struct Alert {
    pub box_class: &'static str,
    pub title: &'static str,
    pub body: &'static str,
    pub action: &'static str,
    pub href: &'static str,
}

pub struct Stat {
    pub label: &'static str,
    pub fig: &'static str,
    pub delta: &'static str,
}

pub struct Tier {
    pub name: &'static str,
    pub sub: &'static str,
    pub status_class: &'static str,
    pub status_label: &'static str,
    pub used: &'static str,
    pub of: &'static str,
    pub pct: u8,
    pub warn: bool,
    pub limited: bool,
    pub low: u8,
    pub high: u8,
    pub bar_note: &'static str,
    pub stats: &'static [Pair],
}

pub struct JobRow {
    pub kind: &'static str,
    pub id: &'static str,
    pub target: &'static str,
    pub sub: &'static str,
    pub origin_kind: &'static str,
    pub origin_label: &'static str,
    pub status_class: &'static str,
    pub status_label: &'static str,
    pub pct: u8,
    pub has_pct: bool,
    pub note: &'static str,
    pub attempt: &'static str,
    pub age: &'static str,
    pub bad: bool,
    pub selected: bool,
}

pub struct FixityRow {
    pub item: &'static str,
    pub sub: &'static str,
    pub origin_kind: &'static str,
    pub origin_label: &'static str,
    pub place: &'static str,
    pub problem_class: &'static str,
    pub problem_label: &'static str,
    pub problem_sub: &'static str,
    pub found: &'static str,
    pub action_label: &'static str,
}

pub struct CoverageRow {
    pub kind: &'static str,
    pub label: &'static str,
    pub items: &'static str,
    pub bytes: &'static str,
    pub bar: &'static str,
}

pub struct UserRow {
    pub initial: &'static str,
    pub name: &'static str,
    pub sub: &'static str,
    pub role: &'static str,
    pub quota: &'static str,
    pub used: &'static str,
    pub pct: u8,
    pub warn: bool,
    pub last: &'static str,
    pub status_class: &'static str,
    pub status_label: &'static str,
}

pub struct TokenRow {
    pub name: &'static str,
    pub owner: &'static str,
    pub scopes: &'static str,
    pub last: &'static str,
    pub expires: &'static str,
}

pub struct AuditRow {
    pub time: &'static str,
    pub actor: &'static str,
    pub action: &'static str,
    pub target: &'static str,
    pub ip: &'static str,
    pub detail: &'static str,
}

pub struct SnapshotRow {
    pub date: &'static str,
    pub db: &'static str,
    pub blobs: &'static str,
    pub checksum: &'static str,
    pub status_class: &'static str,
    pub status_label: &'static str,
    pub action: &'static str,
}

pub struct LiveKey {
    pub key: &'static str,
    pub hint: &'static str,
}

pub struct RestartKey {
    pub key: &'static str,
    pub note: &'static str,
}

pub struct SecretRow {
    pub name: &'static str,
    pub state: &'static str,
    pub note: &'static str,
}

pub struct LogLine {
    pub ts: &'static str,
    pub level: &'static str,
    pub class: &'static str,
    pub module: &'static str,
    pub msg: &'static str,
}

pub struct JobLogRow {
    pub id: &'static str,
    pub kind: &'static str,
    pub lines: &'static str,
    pub retained: &'static str,
}

pub struct Replica {
    pub tier: &'static str,
    pub icon: &'static str,
    pub key: &'static str,
    pub state_class: &'static str,
    pub state_label: &'static str,
    pub verified: &'static str,
    pub bytes: &'static str,
}

pub struct RefItem {
    pub title: &'static str,
    pub origin_kind: &'static str,
    pub origin_label: &'static str,
    pub added: &'static str,
}

pub struct Blob {
    pub hash: &'static str,
    pub short: &'static str,
    pub sha256: &'static str,
    pub size_human: &'static str,
    pub size_bytes: &'static str,
    pub mime: &'static str,
    pub sniff: &'static str,
    pub kind: &'static str,
    pub created: &'static str,
    pub last_read: &'static str,
    pub replicas: &'static [Replica],
    pub items: &'static [RefItem],
}

pub struct SeedRow {
    pub name: &'static str,
    pub kind: &'static str,
    pub entry: &'static str,
    pub schedule: &'static str,
    pub last: &'static str,
    pub pages: &'static str,
    pub bytes: &'static str,
    pub status_class: &'static str,
    pub status_label: &'static str,
}

pub struct HostRow {
    pub host: &'static str,
    pub robots: &'static str,
    pub delay: &'static str,
    pub failures: &'static str,
    pub bytes: &'static str,
    pub status_class: &'static str,
    pub status_label: &'static str,
}

pub struct IntegrityRow {
    pub target: &'static str,
    pub sub: &'static str,
    pub problem: &'static str,
    pub replicas: &'static str,
    pub action: &'static str,
}

pub struct QuarantineRow {
    pub hash: &'static str,
    pub reason: &'static str,
    pub action: &'static str,
}

pub struct OrphanRow {
    pub path: &'static str,
    pub size: &'static str,
    pub cause: &'static str,
    pub action: &'static str,
}

pub struct BlockRow {
    pub hash: &'static str,
    pub reason: &'static str,
    pub matched: &'static str,
    pub action: &'static str,
}

pub struct TakedownRow {
    pub date: &'static str,
    pub target: &'static str,
    pub sub: &'static str,
    pub requester: &'static str,
    pub reason: &'static str,
    pub status_class: &'static str,
    pub status_label: &'static str,
    pub action: &'static str,
}

pub struct AttemptRow {
    pub n: &'static str,
    pub started: &'static str,
    pub duration: &'static str,
    pub wait: &'static str,
    pub status_class: &'static str,
    pub status_label: &'static str,
}

pub struct EventRow {
    pub time: &'static str,
    pub kind: &'static str,
    pub sub: &'static str,
}

pub struct SavedSearch {
    pub name: &'static str,
    pub sub: &'static str,
    pub chips: &'static [Pair],
    pub rss: bool,
}

#[derive(Clone)]
pub struct AdminState {
    pub now: OffsetDateTime,
    pub alerts: &'static [Alert],
    pub overview_stats: &'static [Stat],
    pub tiers: &'static [Tier],
    pub overview_jobs: &'static [JobRow],
    pub fixity: &'static [FixityRow],
    pub coverage: &'static [CoverageRow],
    pub users: &'static [UserRow],
    pub tokens: &'static [TokenRow],
    pub audit: &'static [AuditRow],
    pub snapshots: &'static [SnapshotRow],
    pub live_keys: &'static [LiveKey],
    pub restart_keys: &'static [RestartKey],
    pub secrets: &'static [SecretRow],
    pub log_lines: &'static [LogLine],
    pub job_logs: &'static [JobLogRow],
    pub blobs: &'static [Blob],
    pub seeds: &'static [SeedRow],
    pub hosts: &'static [HostRow],
    pub integrity_failures: &'static [IntegrityRow],
    pub quarantine: &'static [QuarantineRow],
    pub orphans: &'static [OrphanRow],
    pub blocklist: &'static [BlockRow],
    pub takedowns: &'static [TakedownRow],
    pub queue: &'static [JobRow],
    pub attempts: &'static [AttemptRow],
    pub progress_events: &'static [EventRow],
    pub saved_searches: &'static [SavedSearch],
}

impl AdminState {
    /// Fixture state for every admin screen.
    pub fn fixtures() -> Self {
        Self {
            now: OffsetDateTime::now_utc(),
            alerts: ALERTS,
            overview_stats: OVERVIEW_STATS,
            tiers: TIERS,
            overview_jobs: OVERVIEW_JOBS,
            fixity: FIXITY,
            coverage: COVERAGE,
            users: USERS,
            tokens: TOKENS,
            audit: AUDIT,
            snapshots: SNAPSHOTS,
            live_keys: LIVE_KEYS,
            restart_keys: RESTART_KEYS,
            secrets: SECRETS,
            log_lines: LOG_LINES,
            job_logs: JOB_LOGS,
            blobs: BLOBS,
            seeds: SEEDS,
            hosts: HOSTS,
            integrity_failures: INTEGRITY,
            quarantine: QUARANTINE,
            orphans: ORPHANS,
            blocklist: BLOCKLIST,
            takedowns: TAKEDOWNS,
            queue: QUEUE,
            attempts: ATTEMPTS,
            progress_events: PROGRESS_EVENTS,
            saved_searches: SAVED_SEARCHES,
        }
    }

    /// Resolve a blob by full hash, unique prefix, or the `latest` alias used by
    /// the admin subnav.
    pub fn find_blob(&self, hash: &str) -> Option<&'static Blob> {
        if hash == "latest" {
            return self.blobs.first();
        }
        self.blobs
            .iter()
            .find(|b| hash.len() >= 4 && (b.hash.starts_with(hash) || b.short.starts_with(hash)))
    }
}

const ALERTS: &[Alert] = &[
    Alert {
        box_class: "s-bad-box",
        title: "5 fixity failures need review.",
        body: "1 upstream digest mismatch, 2 corrupt replicas, 2 missing replicas.",
        action: "Review",
        href: "#fixity",
    },
    Alert {
        box_class: "s-warn-box",
        title: "nvme-hot is above its high watermark.",
        body: "83% used against 80%. Evicting 112 GiB of unpinned, replicated blobs to reach the low watermark of 65%.",
        action: "Open tiers",
        href: "#tiers",
    },
    Alert {
        box_class: "",
        title: "The Internet Archive is throttling ingest.",
        body: "3 responses with 429 in the last 10 minutes. Jobs are waiting, not failing. Next attempt in 4 minutes.",
        action: "",
        href: "",
    },
];

const OVERVIEW_STATS: &[Stat] = &[
    Stat {
        label: "Items",
        fig: "48,213",
        delta: "+312 vs previous 7 days",
    },
    Stat {
        label: "Unique bytes stored",
        fig: "2.31 TiB",
        delta: "+41 GiB vs previous 7 days",
    },
    Stat {
        label: "Saved by deduplication",
        fig: "184 GiB",
        delta: "5.1% of bytes ingested",
    },
    Stat {
        label: "Jobs waiting",
        fig: "14",
        delta: "6 running, 2 failed in the last 24 h",
    },
];

const TIERS: &[Tier] = &[
    Tier {
        name: "nvme-hot",
        sub: "hot · local · priority 10",
        status_class: "warn",
        status_label: "above high watermark",
        used: "1.51 TiB",
        of: "of 1.82 TiB",
        pct: 83,
        warn: true,
        limited: true,
        low: 65,
        high: 80,
        bar_note: "",
        stats: &[
            Pair {
                k: "present",
                v: "39,004",
            },
            Pair {
                k: "evicted to warm",
                v: "9,209",
            },
            Pair {
                k: "evicting now",
                v: "380",
            },
            Pair {
                k: "corrupt",
                v: "0",
            },
            Pair {
                k: "growth",
                v: "+41 GiB / 7 d",
            },
        ],
    },
    Tier {
        name: "nas-warm",
        sub: "warm · NFS mount · priority 50",
        status_class: "bad",
        status_label: "2 corrupt replicas",
        used: "2.30 TiB",
        of: "of 12.0 TiB",
        pct: 19,
        warn: false,
        limited: true,
        low: 0,
        high: 85,
        bar_note: "",
        stats: &[
            Pair {
                k: "present",
                v: "48,198",
            },
            Pair {
                k: "pending",
                v: "13",
            },
            Pair {
                k: "corrupt",
                v: "2",
            },
            Pair {
                k: "missing",
                v: "0",
            },
            Pair {
                k: "last scrub",
                v: "today 03:14",
            },
        ],
    },
    Tier {
        name: "s3-cold",
        sub: "cold · S3 · priority 90",
        status_class: "warn",
        status_label: "600 waiting",
        used: "2.29 TiB",
        of: "in bucket localwayback, no limit set",
        pct: 99,
        warn: false,
        limited: false,
        low: 0,
        high: 0,
        bar_note: "47,611 of 48,213 items replicated. Queue is running at 38 items per minute.",
        stats: &[
            Pair {
                k: "present",
                v: "47,611",
            },
            Pair {
                k: "writing",
                v: "600",
            },
            Pair {
                k: "corrupt",
                v: "0",
            },
            Pair {
                k: "missing",
                v: "2",
            },
            Pair {
                k: "last scrub",
                v: "yesterday 22:41",
            },
        ],
    },
];

const OVERVIEW_JOBS: &[JobRow] = &[
    JobRow {
        kind: "ia_item_ingest",
        id: "01JD9K2P4A",
        target: "gratefuldead 1977-05-08",
        sub: "22 files, 1.38 GiB",
        origin_kind: "ia-item",
        origin_label: "IA · item",
        status_class: "run",
        status_label: "running",
        pct: 73,
        has_pct: true,
        note: "16 of 22 files",
        attempt: "1 of 5",
        age: "4 min",
        bad: false,
        selected: false,
    },
    JobRow {
        kind: "ia_cdx_ingest",
        id: "01JD9J8W1C",
        target: "geocities.com/SiliconValley/Lakes/3318/*",
        sub: "37 captures",
        origin_kind: "ia-wayback",
        origin_label: "IA · wayback",
        status_class: "warn",
        status_label: "throttled by IA",
        pct: 52,
        has_pct: true,
        note: "19 of 37, next try in 4 min",
        attempt: "1 of 5",
        age: "11 min",
        bad: false,
        selected: false,
    },
    JobRow {
        kind: "crawl_run",
        id: "01JD9H7Q5T",
        target: "pixelpete.example.org",
        sub: "seed sd_01JBX, run cr_01JC4",
        origin_kind: "crawl",
        origin_label: "crawl",
        status_class: "run",
        status_label: "running",
        pct: 64,
        has_pct: true,
        note: "1,284 of 2,000 pages",
        attempt: "1 of 1",
        age: "19 min",
        bad: false,
        selected: false,
    },
    JobRow {
        kind: "tier_replicate",
        id: "01JD9E3R8V",
        target: "600 blobs to s3-cold",
        sub: "batch 12 of 12",
        origin_kind: "",
        origin_label: "not applicable",
        status_class: "run",
        status_label: "running",
        pct: 22,
        has_pct: true,
        note: "132 of 600",
        attempt: "1 of 5",
        age: "1 h 02",
        bad: false,
        selected: false,
    },
    JobRow {
        kind: "evict_to_watermark",
        id: "01JD9G1N2D",
        target: "nvme-hot, target 65%",
        sub: "112 GiB to move",
        origin_kind: "",
        origin_label: "not applicable",
        status_class: "run",
        status_label: "running",
        pct: 34,
        has_pct: true,
        note: "380 of 1,104 blobs",
        attempt: "1 of 1",
        age: "37 min",
        bad: false,
        selected: false,
    },
    JobRow {
        kind: "git_repo_sync",
        id: "01JD9M6B9X",
        target: "github/mrk-dev/zinepress",
        sub: "nightly, stagger 02:14",
        origin_kind: "git",
        origin_label: "git",
        status_class: "none",
        status_label: "waiting",
        pct: 0,
        has_pct: false,
        note: "not started",
        attempt: "0 of 5",
        age: "2 min",
        bad: false,
        selected: false,
    },
    JobRow {
        kind: "scrub_blobs",
        id: "01JD9M0E7S",
        target: "nas-warm, 2% sample",
        sub: "scheduled 03:00 daily",
        origin_kind: "",
        origin_label: "not applicable",
        status_class: "none",
        status_label: "waiting",
        pct: 0,
        has_pct: false,
        note: "not started",
        attempt: "0 of 3",
        age: "8 min",
        bad: false,
        selected: false,
    },
    JobRow {
        kind: "preview_render",
        id: "01JD9H4M7C",
        target: "Static Bloom no. 7, spring 1996",
        sub: "pdftotext timed out after 10 s",
        origin_kind: "upload",
        origin_label: "upload",
        status_class: "bad",
        status_label: "failed, will retry",
        pct: 0,
        has_pct: false,
        note: "retry in 12 min",
        attempt: "3 of 5",
        age: "26 min",
        bad: true,
        selected: false,
    },
];

const FIXITY: &[FixityRow] = &[
    FixityRow {
        item: "setlist.jpg",
        sub: "Barton Hall setlist photograph, 1977",
        origin_kind: "ia-item",
        origin_label: "IA · item",
        place: "quarantine/8c41…",
        problem_class: "bad",
        problem_label: "mismatch",
        problem_sub: "sha1 published d3f0…77ab, received 51c8…02e9",
        found: "2026-12-02",
        action_label: "Review",
    },
    FixityRow {
        item: "gd 1977-05-08 d2t07.flac",
        sub: "Grateful Dead, Barton Hall",
        origin_kind: "ia-item",
        origin_label: "IA · item",
        place: "nas-warm",
        problem_class: "bad",
        problem_label: "corrupt replica",
        problem_sub: "healing from nvme-hot, 40%",
        found: "2026-12-03",
        action_label: "Heal now",
    },
    FixityRow {
        item: "static-bloom-06.pdf",
        sub: "Static Bloom no. 6, winter 1995",
        origin_kind: "upload",
        origin_label: "upload",
        place: "nas-warm",
        problem_class: "bad",
        problem_label: "corrupt replica",
        problem_sub: "heal queued behind 1 job",
        found: "2026-12-03",
        action_label: "Heal now",
    },
    FixityRow {
        item: "deadlists-2004.warc.gz",
        sub: "6,418 records",
        origin_kind: "warc",
        origin_label: "WARC",
        place: "s3-cold",
        problem_class: "warn",
        problem_label: "missing replica",
        problem_sub: "object not found in bucket",
        found: "2026-12-03",
        action_label: "Copy again",
    },
    FixityRow {
        item: "The Ithaca Times, 13 May 1977",
        sub: "ithaca-times-1977-05-13.pdf",
        origin_kind: "upload",
        origin_label: "upload",
        place: "s3-cold",
        problem_class: "warn",
        problem_label: "missing replica",
        problem_sub: "object not found in bucket",
        found: "2026-12-03",
        action_label: "Copy again",
    },
];

const COVERAGE: &[CoverageRow] = &[
    CoverageRow {
        kind: "ia-item",
        label: "IA · item",
        items: "14,902",
        bytes: "725 GiB",
        bar: "w-31",
    },
    CoverageRow {
        kind: "ia-wayback",
        label: "IA · wayback",
        items: "9,310",
        bytes: "561 GiB",
        bar: "w-24",
    },
    CoverageRow {
        kind: "upload",
        label: "upload",
        items: "11,744",
        bytes: "446 GiB",
        bar: "w-19",
    },
    CoverageRow {
        kind: "warc",
        label: "WARC",
        items: "38",
        bytes: "402 GiB",
        bar: "w-17",
    },
    CoverageRow {
        kind: "crawl",
        label: "crawl",
        items: "11,157",
        bytes: "141 GiB",
        bar: "w-6",
    },
    CoverageRow {
        kind: "git",
        label: "git",
        items: "1,062",
        bytes: "64 GiB",
        bar: "w-3",
    },
];

const USERS: &[UserRow] = &[
    UserRow {
        initial: "J",
        name: "jonas",
        sub: "jonas@localwayback",
        role: "admin",
        quota: "∞",
        used: "—",
        pct: 0,
        warn: false,
        last: "2 h ago",
        status_class: "ok",
        status_label: "active",
    },
    UserRow {
        initial: "M",
        name: "mara",
        sub: "mara@localwayback",
        role: "curator",
        quota: "500 GiB",
        used: "312 GiB",
        pct: 62,
        warn: false,
        last: "now",
        status_class: "ok",
        status_label: "active",
    },
    UserRow {
        initial: "I",
        name: "ines",
        sub: "ines@localwayback",
        role: "uploader",
        quota: "100 GiB",
        used: "91 GiB · 91%",
        pct: 91,
        warn: true,
        last: "yesterday",
        status_class: "ok",
        status_label: "active",
    },
    UserRow {
        initial: "S",
        name: "stafford-history",
        sub: "service account",
        role: "uploader",
        quota: "2 TiB",
        used: "760 GiB",
        pct: 38,
        warn: false,
        last: "3 days ago",
        status_class: "warn",
        status_label: "token expires in 6 days",
    },
    UserRow {
        initial: "R",
        name: "reader",
        sub: "public account",
        role: "viewer",
        quota: "—",
        used: "—",
        pct: 0,
        warn: false,
        last: "1 week ago",
        status_class: "none",
        status_label: "2fa not set",
    },
];

const TOKENS: &[TokenRow] = &[
    TokenRow {
        name: "stafford-import",
        owner: "stafford-history",
        scopes: "items:write, uploads:write",
        last: "3 days ago",
        expires: "2027-01-02",
    },
    TokenRow {
        name: "mara-cli",
        owner: "mara",
        scopes: "items:read, search",
        last: "yesterday",
        expires: "never",
    },
    TokenRow {
        name: "monitoring",
        owner: "jonas",
        scopes: "metrics:read, health:read",
        last: "1 min ago",
        expires: "never",
    },
];

const AUDIT: &[AuditRow] = &[
    AuditRow {
        time: "14:02:11",
        actor: "mara",
        action: "item.origin.corrected",
        target: "item 01JD4ZQ8M2",
        ip: "10.0.0.4",
        detail: "ia_item → ia_wayback; requester wrote <script>alert('review')</script>",
    },
    AuditRow {
        time: "13:58:40",
        actor: "jonas",
        action: "tier.placement.changed",
        target: "placement rule “warc”",
        ip: "10.0.0.2",
        detail: "replicate s3-cold → nas-warm + s3-cold",
    },
    AuditRow {
        time: "13:41:07",
        actor: "system",
        action: "blob.healed",
        target: "blob 9c02…1de7",
        ip: "—",
        detail: "from nas-warm to nvme-hot, digest matched",
    },
    AuditRow {
        time: "13:22:19",
        actor: "mara",
        action: "collection.rule.created",
        target: "small-web rule 3",
        ip: "10.0.0.4",
        detail: "size > 2 GiB → nas-warm",
    },
    AuditRow {
        time: "12:04:55",
        actor: "jonas",
        action: "user.quota.changed",
        target: "ines",
        ip: "10.0.0.2",
        detail: "100 GiB → 100 GiB (no change, re-saved)",
    },
    AuditRow {
        time: "11:47:02",
        actor: "system",
        action: "fixity.mismatch",
        target: "item 01JD5A1Q7K",
        ip: "—",
        detail: "IA md5 differs; blob quarantined",
    },
    AuditRow {
        time: "10:12:33",
        actor: "mara",
        action: "takedown.applied",
        target: "item 01JD2M9X4P",
        ip: "10.0.0.4",
        detail: "payload removed, metadata tombstoned",
    },
];

const SNAPSHOTS: &[SnapshotRow] = &[
    SnapshotRow {
        date: "2026-12-04 03:00",
        db: "1.4 GiB",
        blobs: "7,300 / 7,300",
        checksum: "9c02…7de7",
        status_class: "ok",
        status_label: "verified",
        action: "Restore notes",
    },
    SnapshotRow {
        date: "2026-12-03 03:00",
        db: "1.4 GiB",
        blobs: "7,296 / 7,296",
        checksum: "41fe…20c1",
        status_class: "ok",
        status_label: "verified",
        action: "Restore notes",
    },
    SnapshotRow {
        date: "2026-12-02 03:00",
        db: "1.4 GiB",
        blobs: "7,288 / 7,290",
        checksum: "b71c…4d11",
        status_class: "warn",
        status_label: "2 blobs missing on cold",
        action: "Inspect",
    },
    SnapshotRow {
        date: "2026-11-01 03:00",
        db: "1.3 GiB",
        blobs: "7,102 / 7,102",
        checksum: "2af9…9910",
        status_class: "ok",
        status_label: "verified",
        action: "Restore notes",
    },
];

const LIVE_KEYS: &[LiveKey] = &[
    LiveKey {
        key: "storage.tiers[].high_watermark_pct",
        hint: "takes effect on the next eviction pass",
    },
    LiveKey {
        key: "ingest.crawl.default_delay_ms",
        hint: "new fetches only; in-flight hosts keep their delay",
    },
    LiveKey {
        key: "ingest.ia.min_interval_ms",
        hint: "shared limiter updates immediately",
    },
    LiveKey {
        key: "replay.missing_asset_policy",
        hint: "per-request; cached rewrites are keyed by policy",
    },
    LiveKey {
        key: "preview.max_inline_bytes",
        hint: "affects new previews only",
    },
];

const RESTART_KEYS: &[RestartKey] = &[
    RestartKey {
        key: "server.bind",
        note: "listener socket",
    },
    RestartKey {
        key: "database.url",
        note: "connection pool",
    },
    RestartKey {
        key: "storage.data_dir",
        note: "data directory",
    },
    RestartKey {
        key: "ingest.dht.listen_port",
        note: "UDP socket",
    },
    RestartKey {
        key: "auth.session_days",
        note: "session signer",
    },
];

const SECRETS: &[SecretRow] = &[
    SecretRow {
        name: "LW_MASTER_KEY",
        state: "••••••••••••",
        note: "from env",
    },
    SecretRow {
        name: "github token",
        state: "••••••••",
        note: "encrypted, 2 sources",
    },
    SecretRow {
        name: "s3 secret",
        state: "••••••••",
        note: "encrypted",
    },
    SecretRow {
        name: "ia s3 keys",
        state: "not configured",
        note: "",
    },
];

const LOG_LINES: &[LogLine] = &[
    LogLine {
        ts: "14:02:11.412",
        level: "INFO",
        class: "",
        module: "server::items",
        msg: "item 01JD4ZQ8M2 served raw range 0-1048575",
    },
    LogLine {
        ts: "14:02:10.988",
        level: "INFO",
        class: "",
        module: "storage::router",
        msg: "read nvme-hot primary, replica verified 2 h ago",
    },
    LogLine {
        ts: "14:01:58.204",
        level: "WARN",
        class: "warn",
        module: "ingest::dht",
        msg: "hourly infohash cap reached (40,000), pausing until 15:00",
    },
    LogLine {
        ts: "14:01:40.771",
        level: "INFO",
        class: "",
        module: "ingest::ia",
        msg: "throttled by upstream, retry in 30 s (Retry-After: 30)",
    },
    LogLine {
        ts: "14:01:12.006",
        level: "ERROR",
        class: "err",
        module: "ingest::torrent",
        msg: "piece 2040 failed sha1 for e7712a0c, peer down-weighted",
    },
    LogLine {
        ts: "14:00:59.540",
        level: "INFO",
        class: "",
        module: "jobs",
        msg: "claimed torrent_fetch 01JD9F2K attempt 1",
    },
    LogLine {
        ts: "14:00:43.118",
        level: "WARN",
        class: "warn",
        module: "storage::local",
        msg: "nas-warm latency 412 ms, above soft threshold 250 ms",
    },
    LogLine {
        ts: "14:00:02.004",
        level: "INFO",
        class: "",
        module: "preview::pdf",
        msg: "derivative hit for item 01JD4ZQ8M2 (pdf page 1)",
    },
    LogLine {
        ts: "13:59:51.882",
        level: "INFO",
        class: "",
        module: "web::replay",
        msg: "nearest capture 19980614221000 for example.org/docs/start.html",
    },
];

const JOB_LOGS: &[JobLogRow] = &[
    JobLogRow {
        id: "01JD9F2K",
        kind: "torrent_fetch",
        lines: "412",
        retained: "90 days",
    },
    JobLogRow {
        id: "01JD8C1A",
        kind: "crawl_run",
        lines: "1,204",
        retained: "90 days",
    },
    JobLogRow {
        id: "01JD7B0Q",
        kind: "ia_item_ingest",
        lines: "88",
        retained: "90 days",
    },
];

const REPLICAS: &[Replica] = &[
    Replica {
        tier: "nvme-hot",
        icon: "i-hard-drive",
        key: "9c/02/9c02…",
        state_class: "s-ok",
        state_label: "present",
        verified: "2 h ago",
        bytes: "2.1 GiB",
    },
    Replica {
        tier: "nas-warm",
        icon: "i-server",
        key: "9c/02/9c02…",
        state_class: "s-ok",
        state_label: "present",
        verified: "yesterday",
        bytes: "2.1 GiB",
    },
    Replica {
        tier: "s3-cold",
        icon: "i-cloud",
        key: "9c/02/9c02…",
        state_class: "s-ok",
        state_label: "present",
        verified: "3 days ago",
        bytes: "2.1 GiB",
    },
];

const REF_ITEMS: &[RefItem] = &[
    RefItem {
        title: "nightowl-bbs-1997.iso",
        origin_kind: "torrent",
        origin_label: "torrent",
        added: "2026-11-28",
    },
    RefItem {
        title: "nightowl-bbs-1997 (IA item)",
        origin_kind: "ia-item",
        origin_label: "IA · item",
        added: "2026-11-20",
    },
];

const BLOBS: &[Blob] = &[Blob {
    hash: "9c02a1f4c8b3d76e5a09f2c4b1e7d9a3c6f80b2d4e6a8c0f2b4d6e8a0c2f4e6b",
    short: "9c02a1…7de7",
    sha256: "41fe8820c1b7a9f3d4e6c8a0b2d4f6e8a0c2b4d6e8f0a2c4b6d8e0f2a4c6b8",
    size_human: "2.1 GiB",
    size_bytes: "2,147,483,648 bytes",
    mime: "application/octet-stream",
    sniff: "ISO 9660",
    kind: "software",
    created: "2026-11-28 13:58 UTC via torrent_fetch",
    last_read: "2026-12-04 14:02 UTC",
    replicas: REPLICAS,
    items: REF_ITEMS,
}];

const SEEDS: &[SeedRow] = &[
    SeedRow {
        name: "small-web-1998",
        kind: "url",
        entry: "example.org (prefix)",
        schedule: "0 3 * * 0",
        last: "2026-11-30",
        pages: "1,204",
        bytes: "4.2 GiB",
        status_class: "ok",
        status_label: "done",
    },
    SeedRow {
        name: "gopher-uvm",
        kind: "sitemap",
        entry: "gopher.uvm.edu/sitemap.xml",
        schedule: "0 4 1 * *",
        last: "2026-11-01",
        pages: "188",
        bytes: "412 MiB",
        status_class: "ok",
        status_label: "done",
    },
    SeedRow {
        name: "bbs-listings",
        kind: "ia_cdx",
        entry: "cdx: bbs.* 1994–1999",
        schedule: "0 2 * * 0",
        last: "2026-10-26",
        pages: "612",
        bytes: "8.8 GiB",
        status_class: "warn",
        status_label: "budget stopped",
    },
    SeedRow {
        name: "static-bloom",
        kind: "feed",
        entry: "staticbloom.example/feed.xml",
        schedule: "0 6 * * 3",
        last: "2026-12-03",
        pages: "84",
        bytes: "1.1 GiB",
        status_class: "ok",
        status_label: "done",
    },
    SeedRow {
        name: "local-history",
        kind: "manifest",
        entry: "/mnt/incoming/lh-urls.jsonl",
        schedule: "manual",
        last: "2026-11-18",
        pages: "3,412",
        bytes: "63 GiB",
        status_class: "ok",
        status_label: "done",
    },
];

const HOSTS: &[HostRow] = &[
    HostRow {
        host: "example.org",
        robots: "allow",
        delay: "1,000 ms",
        failures: "0",
        bytes: "812 MiB",
        status_class: "ok",
        status_label: "closed",
    },
    HostRow {
        host: "staticbloom.example",
        robots: "allow · crawl-delay 5",
        delay: "5,000 ms",
        failures: "0",
        bytes: "1.1 GiB",
        status_class: "ok",
        status_label: "closed",
    },
    HostRow {
        host: "bbs.retro.example",
        robots: "allow",
        delay: "1,000 ms",
        failures: "5",
        bytes: "0 B",
        status_class: "warn",
        status_label: "open · 30 min",
    },
    HostRow {
        host: "gopher.uvm.edu",
        robots: "n/a (non-http)",
        delay: "2,000 ms",
        failures: "0",
        bytes: "0 B",
        status_class: "none",
        status_label: "skipped",
    },
];

const INTEGRITY: &[IntegrityRow] = &[
    IntegrityRow {
        target: "01JD5A1Q7K",
        sub: "IA md5 mismatch",
        problem: "upstream digest differs",
        replicas: "3 present",
        action: "Inspect",
    },
    IntegrityRow {
        target: "9c02…7de7",
        sub: "bad read on cold",
        problem: "range read returned short body",
        replicas: "2 present",
        action: "View log",
    },
    IntegrityRow {
        target: "41fe…20c1",
        sub: "missing on NAS",
        problem: "file absent during reconcile",
        replicas: "2 present",
        action: "View log",
    },
];

const QUARANTINE: &[QuarantineRow] = &[
    QuarantineRow {
        hash: "a1c4…9e02",
        reason: "upstream digest mismatch · item 01JD5A1Q7K",
        action: "Compare",
    },
    QuarantineRow {
        hash: "77aa…c49a",
        reason: "imported from a WARC with no declared digest",
        action: "Verify manually",
    },
    QuarantineRow {
        hash: "0b93…7de7",
        reason: "truncated upload, incomplete body",
        action: "Delete",
    },
];

const ORPHANS: &[OrphanRow] = &[
    OrphanRow {
        path: "hot/blobs/3b/1f/3b1f…",
        size: "84 MiB",
        cause: "crash between rename and commit",
        action: "Adopt",
    },
    OrphanRow {
        path: "nas/blobs/cc/12/cc12…",
        size: "1.2 GiB",
        cause: "deleted item, blob still referenced",
        action: "Inspect",
    },
];

const BLOCKLIST: &[BlockRow] = &[
    BlockRow {
        hash: "9f2c…a1e0",
        reason: "court order",
        matched: "never",
        action: "Remove",
    },
    BlockRow {
        hash: "0b77…41fe",
        reason: "known malware",
        matched: "2026-10-12",
        action: "Detail",
    },
];

const TAKEDOWNS: &[TakedownRow] = &[
    TakedownRow {
        date: "2026-11-30",
        target: "item 01JD2M9X4P",
        sub: "scanned zine, issue 4",
        requester: "rights holder",
        reason: "copyright",
        status_class: "warn",
        status_label: "review",
        action: "Open",
    },
    TakedownRow {
        date: "2026-11-24",
        target: "item 01JD1B8N0R",
        sub: "personal photos",
        requester: "individual",
        reason: "privacy",
        status_class: "warn",
        status_label: "review",
        action: "Open",
    },
    TakedownRow {
        date: "2026-11-02",
        target: "item 01JCX4Z7Q2",
        sub: "software, licence unclear",
        requester: "publisher",
        reason: "copyright",
        status_class: "ok",
        status_label: "applied",
        action: "View",
    },
    TakedownRow {
        date: "2026-10-18",
        target: "item 01JCV0M3K8",
        sub: "crawl capture",
        requester: "site owner",
        reason: "robots opt-out",
        status_class: "none",
        status_label: "rejected",
        action: "View",
    },
];

const QUEUE: &[JobRow] = &[
    JobRow {
        kind: "ia_item_ingest",
        id: "01JD9K2P4A",
        target: "gratefuldead1977-05-08",
        sub: "22 files, 1.38 GiB",
        origin_kind: "ia-item",
        origin_label: "IA · item",
        status_class: "run",
        status_label: "running",
        pct: 73,
        has_pct: true,
        note: "16 of 22 files",
        attempt: "1 of 5",
        age: "4 min",
        bad: false,
        selected: false,
    },
    JobRow {
        kind: "ia_cdx_ingest",
        id: "01JD9J8W1C",
        target: "geocities.com/SiliconValley/Lakes/3318/*",
        sub: "37 captures",
        origin_kind: "ia-wayback",
        origin_label: "IA · wayback",
        status_class: "warn",
        status_label: "throttled by IA",
        pct: 52,
        has_pct: true,
        note: "19 of 37, next try in 4 min",
        attempt: "1 of 5",
        age: "11 min",
        bad: false,
        selected: false,
    },
    JobRow {
        kind: "crawl_run",
        id: "01JD9H7Q5T",
        target: "pixelpete.example.org",
        sub: "seed sd_01JBX, run cr_01JC4",
        origin_kind: "crawl",
        origin_label: "crawl",
        status_class: "run",
        status_label: "running",
        pct: 64,
        has_pct: true,
        note: "1,284 of 2,000 pages",
        attempt: "1 of 1",
        age: "19 min",
        bad: false,
        selected: false,
    },
    JobRow {
        kind: "torrent_fetch",
        id: "01JD9F2K6M",
        target: "nightowl-bbs-1997.iso",
        sub: "pieces 1,842 of 2,112",
        origin_kind: "torrent",
        origin_label: "torrent",
        status_class: "run",
        status_label: "running",
        pct: 87,
        has_pct: true,
        note: "1,842 of 2,112 pieces",
        attempt: "1 of 5",
        age: "1 h 14",
        bad: false,
        selected: false,
    },
    JobRow {
        kind: "tier_replicate",
        id: "01JD9E3R8V",
        target: "600 blobs to s3-cold",
        sub: "batch 12 of 12",
        origin_kind: "",
        origin_label: "not applicable",
        status_class: "run",
        status_label: "running",
        pct: 22,
        has_pct: true,
        note: "132 of 600",
        attempt: "1 of 5",
        age: "1 h 02",
        bad: false,
        selected: false,
    },
    JobRow {
        kind: "evict_to_watermark",
        id: "01JD9G1N2D",
        target: "nvme-hot, target 65%",
        sub: "112 GiB to move",
        origin_kind: "",
        origin_label: "not applicable",
        status_class: "run",
        status_label: "running",
        pct: 34,
        has_pct: true,
        note: "380 of 1,104 blobs",
        attempt: "1 of 1",
        age: "37 min",
        bad: false,
        selected: false,
    },
    JobRow {
        kind: "git_repo_sync",
        id: "01JD9M6B9X",
        target: "github/mrk-dev/zinepress",
        sub: "nightly, stagger 02:14",
        origin_kind: "git",
        origin_label: "git",
        status_class: "none",
        status_label: "waiting",
        pct: 0,
        has_pct: false,
        note: "not started",
        attempt: "0 of 5",
        age: "2 min",
        bad: false,
        selected: false,
    },
    JobRow {
        kind: "scrub_blobs",
        id: "01JD9M0E7S",
        target: "nas-warm, 2% sample",
        sub: "scheduled 03:00 daily",
        origin_kind: "",
        origin_label: "not applicable",
        status_class: "none",
        status_label: "waiting",
        pct: 0,
        has_pct: false,
        note: "not started",
        attempt: "0 of 3",
        age: "8 min",
        bad: false,
        selected: false,
    },
    JobRow {
        kind: "preview_render",
        id: "01JD9H4M7C",
        target: "Static Bloom no. 7, spring 1996",
        sub: "pdftotext timed out after 10 s",
        origin_kind: "upload",
        origin_label: "upload",
        status_class: "bad",
        status_label: "failed, will retry",
        pct: 0,
        has_pct: false,
        note: "retry in 12 min",
        attempt: "3 of 5",
        age: "26 min",
        bad: true,
        selected: true,
    },
    JobRow {
        kind: "preview_render",
        id: "01JD9G9Z3F",
        target: "Ithaca Times, 6 May 1977",
        sub: "pdftotext timed out after 10 s",
        origin_kind: "upload",
        origin_label: "upload",
        status_class: "bad",
        status_label: "failed, will retry",
        pct: 0,
        has_pct: false,
        note: "retry in 31 min",
        attempt: "2 of 5",
        age: "41 min",
        bad: true,
        selected: false,
    },
];

const ATTEMPTS: &[AttemptRow] = &[
    AttemptRow {
        n: "1",
        started: "13:36:12",
        duration: "10.0 s",
        wait: "first run",
        status_class: "bad",
        status_label: "timed out",
    },
    AttemptRow {
        n: "2",
        started: "13:40:22",
        duration: "10.0 s",
        wait: "after 4 min",
        status_class: "bad",
        status_label: "timed out",
    },
    AttemptRow {
        n: "3",
        started: "13:52:34",
        duration: "10.0 s",
        wait: "after 12 min",
        status_class: "bad",
        status_label: "timed out",
    },
    AttemptRow {
        n: "4",
        started: "14:14:34",
        duration: "—",
        wait: "after 22 min",
        status_class: "none",
        status_label: "scheduled",
    },
];

const PROGRESS_EVENTS: &[EventRow] = &[
    EventRow {
        time: "14:02:11",
        kind: "state",
        sub: "waiting_retry, attempt 3 of 5",
    },
    EventRow {
        time: "13:52:44",
        kind: "error",
        sub: "pdftotext timed out after 10 s",
    },
    EventRow {
        time: "13:52:34",
        kind: "progress",
        sub: "extract_text 0 of 48 pages",
    },
    EventRow {
        time: "13:52:34",
        kind: "state",
        sub: "running, attempt 3 of 5",
    },
];

const SAVED_SEARCHES: &[SavedSearch] = &[
    SavedSearch {
        name: "Mismatches in Dead tapes",
        sub: "last run today 06:00",
        chips: &[
            Pair {
                k: "collection:",
                v: "dead-tapes",
            },
            Pair {
                k: "verified:",
                v: "mismatch",
            },
        ],
        rss: true,
    },
    SavedSearch {
        name: "New crawl captures, pixelpete",
        sub: "last run yesterday",
        chips: &[
            Pair {
                k: "origin:",
                v: "crawl",
            },
            Pair {
                k: "domain:",
                v: "pixelpete.example.org",
            },
        ],
        rss: false,
    },
    SavedSearch {
        name: "Zines before 1990",
        sub: "last run 3 days ago",
        chips: &[
            Pair {
                k: "medium:",
                v: "zine",
            },
            Pair {
                k: "year:",
                v: "<1990",
            },
        ],
        rss: false,
    },
    SavedSearch {
        name: "Git threads that vanished upstream",
        sub: "last run today 02:30",
        chips: &[
            Pair {
                k: "origin:",
                v: "git",
            },
            Pair {
                k: "state:",
                v: "vanished",
            },
        ],
        rss: true,
    },
];
