-- LocalWayback initial schema (Phase 1).
--
-- Conventions:
--   * IDs are ULIDs stored as TEXT (portable to Postgres, sortable).
--   * Timestamps are INTEGER Unix epoch milliseconds, UTC. This avoids
--     driver-specific timestamp types and keeps range queries index-friendly
--     on both SQLite and Postgres (BIGINT).
--   * No AUTOINCREMENT: SQLite rowid aliases are avoided for portability.
--   * Enum-like columns are TEXT validated in application code.

CREATE TABLE schema_meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE blobs (
    blake3_hex       TEXT PRIMARY KEY,
    sha256_hex       TEXT NOT NULL,
    size_bytes       INTEGER NOT NULL CHECK (size_bytes >= 0),
    mime             TEXT,
    media_kind       TEXT NOT NULL DEFAULT 'other',
    format_id        TEXT,
    created_at       INTEGER NOT NULL,
    last_accessed_at INTEGER,
    refcount_derived INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX idx_blobs_sha256 ON blobs (sha256_hex);

CREATE TABLE storage_tiers (
    name                TEXT PRIMARY KEY,
    backend_type        TEXT NOT NULL,
    role                TEXT NOT NULL,
    priority            INTEGER NOT NULL,
    writable            INTEGER NOT NULL DEFAULT 1,
    readable            INTEGER NOT NULL DEFAULT 1,
    high_watermark_pct  INTEGER,
    low_watermark_pct   INTEGER,
    max_bytes           INTEGER,
    config_json         TEXT NOT NULL,
    created_at          INTEGER NOT NULL,
    updated_at          INTEGER NOT NULL
);

CREATE TABLE blob_replicas (
    blob_hash   TEXT NOT NULL REFERENCES blobs (blake3_hex) ON DELETE CASCADE,
    tier        TEXT NOT NULL REFERENCES storage_tiers (name),
    backend_key TEXT NOT NULL,
    state       TEXT NOT NULL,
    verified_at INTEGER,
    checksum_ok INTEGER,
    error_count INTEGER NOT NULL DEFAULT 0,
    last_error  TEXT,
    bytes_on_disk INTEGER,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    PRIMARY KEY (blob_hash, tier)
);

CREATE INDEX idx_replicas_tier_state ON blob_replicas (tier, state);
CREATE INDEX idx_replicas_state ON blob_replicas (state);

CREATE TABLE items (
    id                 TEXT PRIMARY KEY,
    title              TEXT NOT NULL,
    description        TEXT,
    original_filename  TEXT,
    primary_blob_hash  TEXT REFERENCES blobs (blake3_hex),
    media_kind         TEXT,
    mime               TEXT,
    source_type        TEXT NOT NULL,
    origin             TEXT NOT NULL,
    origin_verified    TEXT NOT NULL DEFAULT 'not_checked',
    source_ref         TEXT,
    provenance_json    TEXT,
    metadata_json      TEXT,
    visibility         TEXT NOT NULL DEFAULT 'public',
    embargo_until      INTEGER,
    pinned             INTEGER NOT NULL DEFAULT 0,
    version_of         TEXT REFERENCES items (id),
    created_at         INTEGER NOT NULL,
    updated_at         INTEGER NOT NULL,
    deleted_at         INTEGER
);

CREATE INDEX idx_items_primary_blob ON items (primary_blob_hash);
CREATE INDEX idx_items_origin ON items (origin, created_at);
CREATE INDEX idx_items_source_ref ON items (source_ref);

CREATE TABLE origin_checks (
    id         TEXT PRIMARY KEY,
    item_id    TEXT NOT NULL REFERENCES items (id) ON DELETE CASCADE,
    algorithm  TEXT NOT NULL,
    expected   TEXT,
    actual     TEXT,
    verdict    TEXT NOT NULL,
    source_url TEXT,
    checked_at INTEGER NOT NULL,
    UNIQUE (item_id, algorithm)
);

CREATE INDEX idx_origin_checks_item ON origin_checks (item_id);

CREATE TABLE item_derivatives (
    item_id     TEXT NOT NULL REFERENCES items (id) ON DELETE CASCADE,
    kind        TEXT NOT NULL,
    params_json TEXT NOT NULL DEFAULT '{}',
    blob_hash   TEXT REFERENCES blobs (blake3_hex),
    created_at  INTEGER NOT NULL,
    PRIMARY KEY (item_id, kind, params_json)
);

CREATE TABLE collections (
    id           TEXT PRIMARY KEY,
    parent_id    TEXT REFERENCES collections (id),
    slug         TEXT NOT NULL UNIQUE,
    name         TEXT NOT NULL,
    description  TEXT,
    default_tier TEXT REFERENCES storage_tiers (name),
    rules_json   TEXT,
    visibility   TEXT NOT NULL DEFAULT 'public',
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL
);

CREATE INDEX idx_collections_parent ON collections (parent_id);

CREATE TABLE item_collections (
    item_id       TEXT NOT NULL REFERENCES items (id) ON DELETE CASCADE,
    collection_id TEXT NOT NULL REFERENCES collections (id) ON DELETE CASCADE,
    PRIMARY KEY (item_id, collection_id)
);

CREATE INDEX idx_item_collections_collection ON item_collections (collection_id, item_id);

CREATE TABLE tags (
    id        TEXT PRIMARY KEY,
    namespace TEXT NOT NULL DEFAULT '',
    value     TEXT NOT NULL,
    UNIQUE (namespace, value)
);

CREATE INDEX idx_tags_value ON tags (value);

CREATE TABLE item_tags (
    item_id TEXT NOT NULL REFERENCES items (id) ON DELETE CASCADE,
    tag_id  TEXT NOT NULL REFERENCES tags (id) ON DELETE CASCADE,
    PRIMARY KEY (item_id, tag_id)
);

CREATE INDEX idx_item_tags_tag ON item_tags (tag_id, item_id);

CREATE TABLE jobs (
    id               TEXT PRIMARY KEY,
    kind             TEXT NOT NULL,
    payload_json     TEXT NOT NULL,
    status           TEXT NOT NULL,
    priority         INTEGER NOT NULL DEFAULT 0,
    attempts         INTEGER NOT NULL DEFAULT 0,
    max_attempts     INTEGER NOT NULL DEFAULT 5,
    run_after        INTEGER NOT NULL,
    in_flight_until  INTEGER,
    locked_by        TEXT,
    locked_at        INTEGER,
    progress_json    TEXT,
    last_error       TEXT,
    parent_job_id    TEXT REFERENCES jobs (id) ON DELETE SET NULL,
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL
);

CREATE INDEX idx_jobs_status_run_after ON jobs (status, run_after);
CREATE INDEX idx_jobs_kind_status ON jobs (kind, status);
CREATE INDEX idx_jobs_parent ON jobs (parent_job_id);

CREATE TABLE audit_log (
    id          TEXT PRIMARY KEY,
    actor       TEXT NOT NULL,
    action      TEXT NOT NULL,
    target_type TEXT,
    target_id   TEXT,
    detail_json TEXT,
    ip          TEXT,
    created_at  INTEGER NOT NULL
);

CREATE INDEX idx_audit_created ON audit_log (created_at);
CREATE INDEX idx_audit_target ON audit_log (target_type, target_id);

CREATE TABLE users (
    id            TEXT PRIMARY KEY,
    username      TEXT NOT NULL UNIQUE,
    password_hash TEXT,
    role          TEXT NOT NULL DEFAULT 'viewer',
    quota_bytes   INTEGER,
    used_bytes    INTEGER NOT NULL DEFAULT 0,
    totp_secret   TEXT,
    disabled      INTEGER NOT NULL DEFAULT 0,
    created_at    INTEGER NOT NULL,
    last_login_at INTEGER
);

CREATE TABLE api_tokens (
    id           TEXT PRIMARY KEY,
    user_id      TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name         TEXT NOT NULL,
    token_hash   TEXT NOT NULL UNIQUE,
    scopes       TEXT,
    expires_at   INTEGER,
    last_used_at INTEGER,
    created_at   INTEGER NOT NULL
);

CREATE INDEX idx_api_tokens_user ON api_tokens (user_id);

CREATE TABLE sessions (
    id         TEXT PRIMARY KEY,
    user_id    TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    token_hash TEXT NOT NULL UNIQUE,
    csrf       TEXT,
    user_agent TEXT,
    ip         TEXT,
    expires_at INTEGER NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE INDEX idx_sessions_user ON sessions (user_id);
CREATE INDEX idx_sessions_expires ON sessions (expires_at);

CREATE TABLE notifications (
    id           TEXT PRIMARY KEY,
    level        TEXT NOT NULL,
    code         TEXT NOT NULL,
    message      TEXT NOT NULL,
    detail_json  TEXT,
    acknowledged INTEGER NOT NULL DEFAULT 0,
    created_at   INTEGER NOT NULL
);

CREATE INDEX idx_notifications_unack ON notifications (acknowledged, created_at);

CREATE TABLE secrets (
    id         TEXT PRIMARY KEY,
    name       TEXT NOT NULL UNIQUE,
    ciphertext TEXT NOT NULL,
    nonce      TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
