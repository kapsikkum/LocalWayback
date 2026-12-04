-- Item ownership and the takedown blocklist.
--
-- `items.created_by` records the signed-in user that uploaded an item so an
-- uploader may edit or delete their own items (curators and admins may edit
-- any). Rows created before this migration, by the CLI, by importers or with
-- auth disabled stay NULL and are curator/admin-only.
--
-- `blocked_blobs` holds BLAKE3 hashes whose payload was taken down. Ingest
-- refuses the same bytes until an admin unblocks the hash.

ALTER TABLE items ADD COLUMN created_by TEXT REFERENCES users (id) ON DELETE SET NULL;

CREATE INDEX idx_items_created_by ON items (created_by) WHERE created_by IS NOT NULL;

CREATE TABLE blocked_blobs (
    blake3_hex   TEXT PRIMARY KEY,
    reason       TEXT NOT NULL DEFAULT '',
    takedown_id  TEXT,
    blocked_by   TEXT NOT NULL,
    blocked_at   INTEGER NOT NULL
);
