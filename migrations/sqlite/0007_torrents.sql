-- Phase 8: torrent metadata archival.
--
-- Metadata-only by default (§10.1). A .torrent is archived as a blob before any
-- payload fetch is possible; file rows start as `missing` and only gain a
-- `blob_hash` after content has actually been fetched and verified. Sources are
-- merged on duplicate info hashes instead of re-downloading the torrent.

CREATE TABLE torrents (
    info_hash         TEXT PRIMARY KEY,
    info_hash_v2      TEXT,
    name              TEXT NOT NULL,
    total_bytes       INTEGER NOT NULL DEFAULT 0 CHECK (total_bytes >= 0),
    piece_length      INTEGER,
    file_count        INTEGER NOT NULL DEFAULT 0 CHECK (file_count >= 0),
    torrent_blob_hash TEXT REFERENCES blobs (blake3_hex),
    magnet            TEXT,
    comment           TEXT,
    created_by        TEXT,
    creation_date     INTEGER,
    private           INTEGER NOT NULL DEFAULT 0,
    is_hybrid         INTEGER NOT NULL DEFAULT 0,
    state             TEXT NOT NULL,
    download_policy   TEXT NOT NULL DEFAULT 'metadata',
    source            TEXT NOT NULL,
    source_ref        TEXT,
    kind              TEXT NOT NULL DEFAULT 'other',
    first_seen_at     INTEGER NOT NULL,
    last_seen_at      INTEGER NOT NULL,
    indexed_at        INTEGER,
    availability_pct  REAL NOT NULL DEFAULT 0,
    bytes_held        INTEGER NOT NULL DEFAULT 0 CHECK (bytes_held >= 0),
    created_at        INTEGER NOT NULL,
    updated_at        INTEGER NOT NULL
);

CREATE UNIQUE INDEX idx_torrents_v2 ON torrents (info_hash_v2)
    WHERE info_hash_v2 IS NOT NULL;
CREATE INDEX idx_torrents_source ON torrents (source, last_seen_at);
CREATE INDEX idx_torrents_state ON torrents (state, last_seen_at);
CREATE INDEX idx_torrents_kind ON torrents (kind, last_seen_at);
CREATE INDEX idx_torrents_size ON torrents (total_bytes);

CREATE TABLE torrent_files (
    info_hash  TEXT NOT NULL REFERENCES torrents (info_hash) ON DELETE CASCADE,
    idx        INTEGER NOT NULL CHECK (idx >= 0),
    path       TEXT NOT NULL,
    size_bytes INTEGER NOT NULL CHECK (size_bytes >= 0),
    blob_hash  TEXT REFERENCES blobs (blake3_hex),
    state      TEXT NOT NULL DEFAULT 'missing',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (info_hash, idx)
);

CREATE INDEX idx_torrent_files_blob ON torrent_files (blob_hash)
    WHERE blob_hash IS NOT NULL;
CREATE INDEX idx_torrent_files_state ON torrent_files (info_hash, state);

CREATE TABLE torrent_trackers (
    info_hash  TEXT NOT NULL REFERENCES torrents (info_hash) ON DELETE CASCADE,
    url        TEXT NOT NULL,
    tier       INTEGER NOT NULL DEFAULT 0,
    kind       TEXT NOT NULL DEFAULT 'announce',
    created_at INTEGER NOT NULL,
    PRIMARY KEY (info_hash, url)
);

CREATE TABLE torrent_webseeds (
    info_hash  TEXT NOT NULL REFERENCES torrents (info_hash) ON DELETE CASCADE,
    url        TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (info_hash, url)
);

-- Operator-defined ingest sources (§10.2). `include_json` carries the source
-- specifics, including the info hash when the row was created by an import.
CREATE TABLE torrent_sources (
    id          TEXT PRIMARY KEY,
    kind        TEXT NOT NULL,
    value       TEXT NOT NULL,
    policy      TEXT NOT NULL DEFAULT 'metadata',
    include_json TEXT,
    enabled     INTEGER NOT NULL DEFAULT 1,
    created_at  INTEGER NOT NULL,
    last_run_at INTEGER
);

CREATE UNIQUE INDEX idx_torrent_sources_identity ON torrent_sources (kind, value);
CREATE INDEX idx_torrent_sources_enabled ON torrent_sources (enabled, kind);

-- Sources seen for a specific torrent. Duplicate info hashes add links here
-- instead of creating a second torrent row or fetching the payload again.
CREATE TABLE torrent_source_links (
    info_hash TEXT NOT NULL REFERENCES torrents (info_hash) ON DELETE CASCADE,
    source_id TEXT NOT NULL REFERENCES torrent_sources (id) ON DELETE CASCADE,
    seen_at   INTEGER NOT NULL,
    PRIMARY KEY (info_hash, source_id)
);

CREATE INDEX idx_torrent_source_links_source ON torrent_source_links (source_id, info_hash);
