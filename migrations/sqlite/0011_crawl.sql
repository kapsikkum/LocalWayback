-- Phase 7: the polite crawler.
--
-- All timestamps are epoch milliseconds (D001). The frontier is durable and
-- keyed by `(run_id, url_key)`; `url_key` is the SURT-ish key from the IA crate
-- (D037) so a crawl enqueue and a replay lookup agree on identity. `url` keeps
-- the operator-visible form with query order preserved while `url_key` is the
-- dedupe key.

CREATE TABLE web_seeds (
    id            TEXT PRIMARY KEY,
    name          TEXT NOT NULL,
    kind          TEXT NOT NULL
                  CHECK (kind IN ('url', 'sitemap', 'feed', 'ia_cdx', 'warc',
                                  'manifest', 'local_list')),
    entry_json    TEXT NOT NULL,
    scope_json    TEXT NOT NULL,
    schedule_cron TEXT,
    enabled       INTEGER NOT NULL DEFAULT 1,
    paused        INTEGER NOT NULL DEFAULT 0,
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL,
    last_run_at   INTEGER,
    last_run_id   TEXT
);

CREATE INDEX idx_web_seeds_due ON web_seeds (enabled, paused, schedule_cron);

CREATE TABLE crawl_runs (
    id             TEXT PRIMARY KEY,
    seed_id        TEXT REFERENCES web_seeds (id) ON DELETE SET NULL,
    job_id         TEXT,
    status         TEXT NOT NULL DEFAULT 'queued'
                   CHECK (status IN ('queued', 'running', 'paused', 'done',
                                     'aborted', 'failed')),
    started_at     INTEGER,
    finished_at    INTEGER,
    counters_json  TEXT NOT NULL DEFAULT '{}',
    stopped_reason TEXT,
    dry_run        INTEGER NOT NULL DEFAULT 0,
    created_at     INTEGER NOT NULL,
    updated_at     INTEGER NOT NULL
);

CREATE INDEX idx_crawl_runs_seed ON crawl_runs (seed_id, created_at DESC);
CREATE INDEX idx_crawl_runs_status ON crawl_runs (status, created_at DESC);

CREATE TABLE crawl_frontier (
    run_id       TEXT NOT NULL REFERENCES crawl_runs (id) ON DELETE CASCADE,
    url          TEXT NOT NULL,
    url_key      TEXT NOT NULL,
    depth        INTEGER NOT NULL,
    parent_url   TEXT,
    priority     INTEGER NOT NULL DEFAULT 0,
    state        TEXT NOT NULL DEFAULT 'queued'
                 CHECK (state IN ('queued', 'inflight', 'done', 'skipped', 'failed')),
    attempts     INTEGER NOT NULL DEFAULT 0,
    last_error   TEXT,
    scheduled_at INTEGER,
    completed_at INTEGER,
    PRIMARY KEY (run_id, url_key)
);

CREATE INDEX idx_crawl_frontier_claim
    ON crawl_frontier (run_id, state, priority, depth, scheduled_at);
CREATE INDEX idx_crawl_frontier_state ON crawl_frontier (run_id, state);

CREATE TABLE crawl_hosts (
    host                  TEXT PRIMARY KEY,
    robots_json           TEXT,
    robots_etag           TEXT,
    robots_fetched_at     INTEGER,
    robots_status         TEXT,
    robots_sitemaps_json  TEXT,
    crawl_delay_ms        INTEGER,
    last_contact_at       INTEGER,
    consecutive_failures  INTEGER NOT NULL DEFAULT 0,
    rate_429              INTEGER NOT NULL DEFAULT 0,
    circuit_open_until    INTEGER,
    blocklisted           INTEGER NOT NULL DEFAULT 0,
    bytes_today           INTEGER NOT NULL DEFAULT 0,
    day_key               TEXT
);

CREATE INDEX idx_crawl_hosts_circuit ON crawl_hosts (circuit_open_until);

CREATE TABLE crawl_url_state (
    url_key         TEXT PRIMARY KEY,
    host            TEXT,
    last_status     INTEGER,
    last_capture_ts TEXT,
    last_etag       TEXT,
    last_modified   TEXT,
    content_digest  TEXT,
    -- Extension over PLAN §5.3: a `revisit` record needs `WARC-Refers-To`,
    -- which names the previous response's `WARC-Record-ID`.
    last_record_id  TEXT,
    times_seen      INTEGER NOT NULL DEFAULT 0,
    query_variants  INTEGER NOT NULL DEFAULT 0,
    last_seen_at    INTEGER
);

CREATE INDEX idx_crawl_url_state_host ON crawl_url_state (host);

CREATE TABLE crawl_redirects (
    run_id       TEXT NOT NULL REFERENCES crawl_runs (id) ON DELETE CASCADE,
    from_url_key TEXT NOT NULL,
    to_url       TEXT NOT NULL,
    status       INTEGER NOT NULL,
    ordinal      INTEGER NOT NULL,
    created_at   INTEGER NOT NULL,
    PRIMARY KEY (run_id, from_url_key, ordinal)
);
