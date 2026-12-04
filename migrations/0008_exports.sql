-- Export bookkeeping: one row per requested BagIt/JSONL export.
--
-- The artifact itself lives under <data>/exports/<id>/ and is only written
-- after the build succeeds; `state` and `error` are the authority for clients.

CREATE TABLE exports (
    id              TEXT PRIMARY KEY,
    scope_kind      TEXT NOT NULL,
    scope_id        TEXT,
    scope_label     TEXT NOT NULL,
    format          TEXT NOT NULL,
    state           TEXT NOT NULL,
    path            TEXT,
    bytes           INTEGER NOT NULL DEFAULT 0,
    item_count      INTEGER NOT NULL DEFAULT 0,
    artifact_sha256 TEXT,
    progress_json   TEXT,
    error           TEXT,
    job_id          TEXT,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL,
    finished_at     INTEGER
);

CREATE INDEX idx_exports_created ON exports (created_at DESC, id DESC);
CREATE INDEX idx_exports_state ON exports (state, created_at);
