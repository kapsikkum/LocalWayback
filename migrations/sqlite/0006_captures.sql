-- Phase 5: Internet Archive item ingest and the Wayback capture index.
--
-- `web_captures` is an index over payloads we actually hold (a blob) or know
-- about from a CDX row. Replay reads the payload by blob hash; WARC imports
-- additionally record the record offset so the original file stays canonical.

CREATE TABLE web_captures (
    id                 TEXT PRIMARY KEY,
    original_url       TEXT NOT NULL,
    url_key            TEXT NOT NULL,
    timestamp_14       TEXT NOT NULL,
    captured_at        INTEGER,
    status             INTEGER,
    mime               TEXT,
    digest             TEXT,
    warc_item_id       TEXT REFERENCES items (id) ON DELETE SET NULL,
    warc_blob_hash     TEXT REFERENCES blobs (blake3_hex) ON DELETE SET NULL,
    warc_offset        INTEGER,
    warc_length        INTEGER,
    record_type        TEXT,
    source_type        TEXT NOT NULL,
    origin             TEXT NOT NULL,
    payload_present    INTEGER NOT NULL DEFAULT 0,
    payload_blob_hash  TEXT REFERENCES blobs (blake3_hex) ON DELETE SET NULL,
    payload_size       INTEGER,
    source_ref         TEXT,
    provenance_json    TEXT,
    created_at         INTEGER NOT NULL,
    updated_at         INTEGER NOT NULL
);

CREATE UNIQUE INDEX idx_web_captures_identity
    ON web_captures (url_key, timestamp_14, digest);
CREATE INDEX idx_web_captures_lookup
    ON web_captures (url_key, timestamp_14);
CREATE INDEX idx_web_captures_ts ON web_captures (timestamp_14);
CREATE INDEX idx_web_captures_payload ON web_captures (payload_blob_hash);

-- Idempotency ledger for IA item files. The key mirrors the IA-published
-- checksum so a re-run with the same metadata is a no-op.
CREATE TABLE ia_item_files (
    id          TEXT PRIMARY KEY,
    identifier  TEXT NOT NULL,
    filename    TEXT NOT NULL,
    checksum    TEXT NOT NULL,
    item_id     TEXT REFERENCES items (id) ON DELETE SET NULL,
    status      TEXT NOT NULL,
    size_bytes  INTEGER,
    error       TEXT,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    UNIQUE (identifier, filename, checksum)
);

CREATE INDEX idx_ia_item_files_identifier
    ON ia_item_files (identifier, filename);

-- One row per imported WARC file, keyed by content so re-imports reuse the
-- stored item instead of creating a new one.
CREATE TABLE warc_imports (
    id          TEXT PRIMARY KEY,
    filename    TEXT NOT NULL,
    sha256      TEXT NOT NULL,
    blob_hash   TEXT REFERENCES blobs (blake3_hex) ON DELETE SET NULL,
    item_id     TEXT REFERENCES items (id) ON DELETE SET NULL,
    records     INTEGER NOT NULL DEFAULT 0,
    responses   INTEGER NOT NULL DEFAULT 0,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    UNIQUE (filename, sha256)
);
