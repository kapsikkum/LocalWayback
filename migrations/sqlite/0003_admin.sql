-- Phase 4: admin console support.
--
-- Doctor runs are persisted so the dashboard can report orphan counts and the
-- last reconciliation without re-walking every tier. Job-kind settings make
-- pause/resume real: the job queue refuses to claim a kind whose concurrency is
-- zero. Tier probe results are the "last probe" shown by the storage panel.

CREATE TABLE doctor_runs (
    id                TEXT PRIMARY KEY,
    started_at        INTEGER NOT NULL,
    finished_at       INTEGER,
    fix               INTEGER NOT NULL DEFAULT 0,
    tier_count        INTEGER NOT NULL DEFAULT 0,
    db_replicas       INTEGER NOT NULL DEFAULT 0,
    storage_files     INTEGER NOT NULL DEFAULT 0,
    missing_in_storage INTEGER NOT NULL DEFAULT 0,
    adopted           INTEGER NOT NULL DEFAULT 0,
    mismatched        INTEGER NOT NULL DEFAULT 0,
    orphans           INTEGER NOT NULL DEFAULT 0,
    quarantined       INTEGER NOT NULL DEFAULT 0,
    still_missing     INTEGER NOT NULL DEFAULT 0,
    errors            INTEGER NOT NULL DEFAULT 0,
    details_json      TEXT,
    last_error        TEXT
);

CREATE INDEX idx_doctor_runs_started ON doctor_runs (started_at DESC);

CREATE TABLE job_kind_config (
    kind        TEXT PRIMARY KEY,
    concurrency INTEGER NOT NULL DEFAULT 1 CHECK (concurrency >= 0),
    updated_at  INTEGER NOT NULL
);

CREATE TABLE tier_probes (
    tier       TEXT PRIMARY KEY REFERENCES storage_tiers (name) ON DELETE CASCADE,
    checked_at INTEGER NOT NULL,
    healthy    INTEGER NOT NULL,
    latency_ms INTEGER NOT NULL DEFAULT 0,
    error      TEXT
);

CREATE INDEX idx_tier_probes_checked ON tier_probes (checked_at DESC);
