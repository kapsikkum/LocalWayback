-- Phase 2: resumable uploads, FTS, trash, quarantine and ingest metadata.
--
-- Portable where it matters (TEXT/BIGINT, ALTER TABLE ADD COLUMN). FTS5 and
-- triggers are SQLite-specific by design; Postgres gets tsvector in a later
-- phase behind the same repository methods.

ALTER TABLE items ADD COLUMN mime_claimed TEXT;
ALTER TABLE items ADD COLUMN size_bytes BIGINT;
ALTER TABLE items ADD COLUMN source_path TEXT;

CREATE INDEX idx_items_created ON items (created_at, id);
CREATE INDEX idx_items_deleted_created ON items (deleted_at, created_at, id);

CREATE TABLE uploads (
    id             TEXT PRIMARY KEY,
    user_id        TEXT REFERENCES users (id) ON DELETE SET NULL,
    filename       TEXT NOT NULL,
    filename_raw   TEXT,
    claimed_mime   TEXT,
    size_hint      BIGINT,
    received_bytes BIGINT NOT NULL DEFAULT 0,
    chunk_size     BIGINT NOT NULL,
    temp_path      TEXT NOT NULL,
    collection_id  TEXT REFERENCES collections (id) ON DELETE SET NULL,
    tags_json      TEXT,
    state          TEXT NOT NULL,
    error          TEXT,
    item_id        TEXT REFERENCES items (id) ON DELETE SET NULL,
    created_at     BIGINT NOT NULL,
    updated_at     BIGINT NOT NULL,
    expires_at     BIGINT NOT NULL
);

CREATE INDEX idx_uploads_state_expires ON uploads (state, expires_at);
CREATE INDEX idx_uploads_item ON uploads (item_id);

CREATE TABLE trash (
    id            TEXT PRIMARY KEY,
    blob_hash     TEXT NOT NULL,
    tier          TEXT NOT NULL,
    backend_key   TEXT NOT NULL,
    trash_key     TEXT NOT NULL,
    size_bytes    BIGINT,
    trashed_at    BIGINT NOT NULL,
    expires_at    BIGINT NOT NULL,
    purged_at     BIGINT,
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
    size_bytes     BIGINT,
    created_at     BIGINT NOT NULL,
    resolved_at    BIGINT,
    action         TEXT
);

CREATE INDEX idx_quarantine_open ON quarantine (resolved_at, created_at);

ALTER TABLE items ADD COLUMN search_vector tsvector;

CREATE INDEX idx_items_search_vector ON items USING GIN (search_vector);

CREATE FUNCTION items_search_vector_refresh() RETURNS trigger AS $$
BEGIN
    IF NEW.deleted_at IS NULL THEN
        NEW.search_vector := to_tsvector('simple',
            coalesce(NEW.title, '') || ' ' ||
            coalesce(NEW.description, '') || ' ' ||
            coalesce(NEW.original_filename, '') || ' ' ||
            coalesce((
                SELECT string_agg(
                    t.namespace || CASE WHEN t.namespace = '' THEN t.value ELSE ':' || t.value END,
                    ' '
                )
                FROM item_tags it JOIN tags t ON t.id = it.tag_id
                WHERE it.item_id = NEW.id
            ), '') || ' ' ||
            coalesce((
                SELECT string_agg(c.name, ' ')
                FROM item_collections ic JOIN collections c ON c.id = ic.collection_id
                WHERE ic.item_id = NEW.id
            ), '')
        );
    ELSE
        NEW.search_vector := NULL;
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER items_search_vector_biu
BEFORE INSERT OR UPDATE ON items
FOR EACH ROW EXECUTE FUNCTION items_search_vector_refresh();
