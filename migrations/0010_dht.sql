-- Phase 9: DHT discovery crawler (§10.6).
--
-- Raw observations are retention-limited; rolled-up discoveries are kept.
-- Nothing here stores payloads or file names from a blocked hash.

CREATE TABLE dht_nodes (
    id             TEXT PRIMARY KEY,          -- 40 hex node id
    addr           TEXT NOT NULL,             -- host:port
    last_seen_at   INTEGER NOT NULL,
    failures       INTEGER NOT NULL DEFAULT 0 CHECK (failures >= 0),
    responded      INTEGER NOT NULL DEFAULT 0,
    routing_bucket INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX idx_dht_nodes_refresh ON dht_nodes (failures, last_seen_at);
CREATE INDEX idx_dht_nodes_bucket ON dht_nodes (routing_bucket, last_seen_at);

CREATE TABLE dht_observations (
    info_hash TEXT NOT NULL,                  -- 40 hex v1 infohash
    node_id   TEXT NOT NULL DEFAULT '',
    addr      TEXT NOT NULL DEFAULT '',
    kind      TEXT NOT NULL,                  -- announce_peer|get_peers|scrape
    seen_at   INTEGER NOT NULL,
    PRIMARY KEY (info_hash, seen_at, addr)
);

CREATE INDEX idx_dht_observations_seen ON dht_observations (seen_at);
CREATE INDEX idx_dht_observations_hash ON dht_observations (info_hash, seen_at);
CREATE INDEX idx_dht_observations_peers ON dht_observations (info_hash, addr);

CREATE TABLE dht_discoveries (
    info_hash      TEXT PRIMARY KEY,
    first_seen_at  INTEGER NOT NULL,
    last_seen_at   INTEGER NOT NULL,
    observations   INTEGER NOT NULL DEFAULT 0,
    metadata_state TEXT NOT NULL DEFAULT 'pending', -- pending|fetched|failed|blocked|skipped
    attempts       INTEGER NOT NULL DEFAULT 0,
    last_error     TEXT
);

CREATE INDEX idx_dht_discoveries_pending
    ON dht_discoveries (metadata_state, attempts, last_seen_at);
CREATE INDEX idx_dht_discoveries_first_seen ON dht_discoveries (first_seen_at);

CREATE TABLE dht_runs (
    id             TEXT PRIMARY KEY,
    started_at     INTEGER NOT NULL,
    finished_at    INTEGER,
    counters_json  TEXT,
    stopped_reason TEXT
);

CREATE INDEX idx_dht_runs_started ON dht_runs (started_at DESC);

CREATE TABLE dht_blocklist (
    sha1_hex TEXT PRIMARY KEY,
    reason   TEXT,
    added_at INTEGER NOT NULL,
    source   TEXT
);

CREATE INDEX idx_dht_blocklist_added ON dht_blocklist (added_at DESC);
