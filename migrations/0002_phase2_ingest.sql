-- Phase 2: resumable uploads, FTS, trash, quarantine and ingest metadata.
--
-- Portable where it matters (TEXT/INTEGER, ALTER TABLE ADD COLUMN). FTS5 and
-- triggers are SQLite-specific by design; Postgres gets tsvector in a later
-- phase behind the same repository methods.

ALTER TABLE items ADD COLUMN mime_claimed TEXT;
ALTER TABLE items ADD COLUMN size_bytes INTEGER;
ALTER TABLE items ADD COLUMN source_path TEXT;

CREATE INDEX idx_items_created ON items (created_at, id);
CREATE INDEX idx_items_deleted_created ON items (deleted_at, created_at, id);

CREATE TABLE uploads (
    id             TEXT PRIMARY KEY,
    user_id        TEXT REFERENCES users (id) ON DELETE SET NULL,
    filename       TEXT NOT NULL,
    filename_raw   TEXT,
    claimed_mime   TEXT,
    size_hint      INTEGER,
    received_bytes INTEGER NOT NULL DEFAULT 0,
    chunk_size     INTEGER NOT NULL,
    temp_path      TEXT NOT NULL,
    collection_id  TEXT REFERENCES collections (id) ON DELETE SET NULL,
    tags_json      TEXT,
    state          TEXT NOT NULL,
    error          TEXT,
    item_id        TEXT REFERENCES items (id) ON DELETE SET NULL,
    created_at     INTEGER NOT NULL,
    updated_at     INTEGER NOT NULL,
    expires_at     INTEGER NOT NULL
);

CREATE INDEX idx_uploads_state_expires ON uploads (state, expires_at);
CREATE INDEX idx_uploads_item ON uploads (item_id);

CREATE TABLE trash (
    id            TEXT PRIMARY KEY,
    blob_hash     TEXT NOT NULL,
    tier          TEXT NOT NULL,
    backend_key   TEXT NOT NULL,
    trash_key     TEXT NOT NULL,
    size_bytes    INTEGER,
    trashed_at    INTEGER NOT NULL,
    expires_at    INTEGER NOT NULL,
    purged_at     INTEGER,
    last_error    TEXT
);

CREATE INDEX idx_trash_expires ON trash (purged_at, expires_at);
CREATE INDEX idx_trash_blob ON trash (blob_hash);

CREATE TABLE quarantine (
    id             TEXT PRIMARY KEY,
    tier           TEXT NOT NULL,
    backend_key    TEXT NOT NULL,
    quarantine_key TEXT NOT NULL,
    reason         TEXT NOT NULL,
    size_bytes     INTEGER,
    created_at     INTEGER NOT NULL,
    resolved_at    INTEGER,
    action         TEXT
);

CREATE INDEX idx_quarantine_open ON quarantine (resolved_at, created_at);

CREATE VIRTUAL TABLE items_fts USING fts5 (
    item_id UNINDEXED,
    title,
    description,
    filename,
    tags,
    collections,
    tokenize = 'unicode61'
);

CREATE TRIGGER items_fts_ai AFTER INSERT ON items BEGIN
    INSERT INTO items_fts (rowid, item_id, title, description, filename, tags, collections)
    VALUES (new.rowid, new.id, new.title, new.description, new.original_filename, '', '');
END;

CREATE TRIGGER items_fts_au AFTER UPDATE ON items BEGIN
    DELETE FROM items_fts WHERE rowid = old.rowid;
    INSERT INTO items_fts (rowid, item_id, title, description, filename, tags, collections)
    SELECT
        new.rowid,
        new.id,
        new.title,
        new.description,
        new.original_filename,
        COALESCE((
            SELECT group_concat(
                t.namespace || CASE WHEN t.namespace = '' THEN t.value ELSE ':' || t.value END,
                ' '
            )
            FROM item_tags it JOIN tags t ON t.id = it.tag_id
            WHERE it.item_id = new.id
        ), ''),
        COALESCE((
            SELECT group_concat(c.name, ' ')
            FROM item_collections ic JOIN collections c ON c.id = ic.collection_id
            WHERE ic.item_id = new.id
        ), '')
    WHERE new.deleted_at IS NULL;
END;

CREATE TRIGGER items_fts_ad AFTER DELETE ON items BEGIN
    DELETE FROM items_fts WHERE rowid = old.rowid;
END;
