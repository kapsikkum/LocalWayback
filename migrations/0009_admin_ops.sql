-- Admin operations: takedown queue and database snapshots.
--
-- A takedown never deletes metadata: applying one sets `items.deleted_at` and
-- records a public notice here, so the item still resolves as a tombstone while
-- its payload stops being served. Backups are ordinary files plus the checksum
-- needed to prove a restore candidate is intact.

ALTER TABLE items ADD COLUMN takedown_notice TEXT;

CREATE TABLE takedowns (
    id            TEXT PRIMARY KEY,
    target_type   TEXT NOT NULL DEFAULT 'item'
                  CHECK (target_type IN ('item')),
    target_id     TEXT NOT NULL,
    requester     TEXT NOT NULL,
    reason        TEXT NOT NULL,
    status        TEXT NOT NULL DEFAULT 'received'
                  CHECK (status IN ('received', 'accepted', 'rejected', 'applied')),
    notice        TEXT,
    resolution    TEXT,
    action_json   TEXT,
    applied_at    INTEGER,
    decided_at    INTEGER,
    decided_by    TEXT,
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL
);

CREATE INDEX idx_takedowns_status ON takedowns (status, created_at DESC);
CREATE INDEX idx_takedowns_target ON takedowns (target_type, target_id);

CREATE TABLE backups (
    id          TEXT PRIMARY KEY,
    filename    TEXT NOT NULL UNIQUE,
    path        TEXT NOT NULL,
    size_bytes  INTEGER NOT NULL CHECK (size_bytes >= 0),
    sha256_hex  TEXT NOT NULL,
    state       TEXT NOT NULL DEFAULT 'created'
                CHECK (state IN ('created', 'verified', 'mismatch', 'missing')),
    created_at  INTEGER NOT NULL,
    verified_at INTEGER,
    last_error  TEXT
);

CREATE INDEX idx_backups_created ON backups (created_at DESC);
