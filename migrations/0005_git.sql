-- Phase 5: git repository mirroring and issue/PR archival.
--
-- The bare mirror lives on disk under `<data_dir>/git/<repo-id>.git`; bundles
-- are content-addressed blobs referenced from `git_repo_snapshots`. Provider
-- payloads are kept verbatim in `raw_json` so pages can be re-rendered after
-- rendering rules change.

CREATE TABLE git_sources (
    id                TEXT PRIMARY KEY,
    name              TEXT NOT NULL UNIQUE,
    kind              TEXT NOT NULL DEFAULT 'generic_git',
    base_url          TEXT,
    token_secret_ref  TEXT,
    include_json      TEXT NOT NULL DEFAULT '{}',
    options_json      TEXT NOT NULL DEFAULT '{}',
    enabled           INTEGER NOT NULL DEFAULT 1,
    created_at        INTEGER NOT NULL,
    updated_at        INTEGER NOT NULL
);

CREATE TABLE git_repos (
    id                    TEXT PRIMARY KEY,
    source_id             TEXT NOT NULL REFERENCES git_sources (id) ON DELETE CASCADE,
    owner                 TEXT NOT NULL,
    name                  TEXT NOT NULL,
    default_branch        TEXT,
    upstream_url          TEXT NOT NULL,
    mirrored_bare_key     TEXT,
    last_fetch_at         INTEGER,
    last_commit_sha       TEXT,
    etag                  TEXT,
    stars                 INTEGER,
    forks                 INTEGER,
    license               TEXT,
    description           TEXT,
    archived              INTEGER NOT NULL DEFAULT 0,
    visibility            TEXT,
    deleted_upstream      INTEGER NOT NULL DEFAULT 0,
    consecutive_failures  INTEGER NOT NULL DEFAULT 0,
    last_error            TEXT,
    created_at            INTEGER NOT NULL,
    updated_at            INTEGER NOT NULL,
    UNIQUE (source_id, owner, name)
);

CREATE INDEX idx_git_repos_source ON git_repos (source_id, owner, name);
CREATE INDEX idx_git_repos_updated ON git_repos (updated_at DESC);

CREATE TABLE git_repo_snapshots (
    id                    TEXT PRIMARY KEY,
    repo_id               TEXT NOT NULL REFERENCES git_repos (id) ON DELETE CASCADE,
    taken_at              INTEGER NOT NULL,
    head_sha              TEXT NOT NULL,
    refs_json             TEXT NOT NULL DEFAULT '{}',
    pack_blob_hashes_json TEXT NOT NULL DEFAULT '[]',
    bundle_blob_hash      TEXT REFERENCES blobs (blake3_hex),
    size_bytes            INTEGER NOT NULL DEFAULT 0,
    rewritten_history     INTEGER NOT NULL DEFAULT 0,
    UNIQUE (repo_id, head_sha)
);

CREATE INDEX idx_git_snapshots_repo ON git_repo_snapshots (repo_id, taken_at DESC);

CREATE TABLE git_threads (
    id                    TEXT PRIMARY KEY,
    repo_id               TEXT NOT NULL REFERENCES git_repos (id) ON DELETE CASCADE,
    kind                  TEXT NOT NULL, -- issue|pull_request|discussion|release|wiki_page
    number                INTEGER NOT NULL,
    external_id           TEXT,
    title                 TEXT NOT NULL,
    body_md               TEXT,
    body_html_snapshot    TEXT,
    state                 TEXT,
    author                TEXT,
    labels_json           TEXT NOT NULL DEFAULT '[]',
    milestone             TEXT,
    created_at_upstream   INTEGER,
    updated_at_upstream   INTEGER,
    closed_at_upstream    INTEGER,
    snapshot_at           INTEGER NOT NULL,
    raw_json              TEXT,
    vanished_upstream     INTEGER NOT NULL DEFAULT 0,
    deleted_upstream      INTEGER NOT NULL DEFAULT 0,
    comment_count         INTEGER NOT NULL DEFAULT 0,
    last_synced_at        INTEGER,
    etag                  TEXT,
    UNIQUE (repo_id, kind, number)
);

CREATE INDEX idx_git_threads_repo_kind ON git_threads (repo_id, kind, updated_at_upstream DESC);
CREATE INDEX idx_git_threads_number ON git_threads (repo_id, number);
CREATE INDEX idx_git_threads_vanished ON git_threads (repo_id, vanished_upstream);

CREATE TABLE git_thread_events (
    id                    TEXT PRIMARY KEY,
    thread_id             TEXT NOT NULL REFERENCES git_threads (id) ON DELETE CASCADE,
    kind                  TEXT NOT NULL, -- body|comment|review|label|assignee|commit|close|merge
    source_key            TEXT NOT NULL, -- stable upstream key or synthetic ordinal
    author                TEXT,
    body_md               TEXT,
    body_html_snapshot    TEXT,
    meta_json             TEXT,
    created_at_upstream   INTEGER,
    snapshot_at           INTEGER NOT NULL,
    ordinal               INTEGER NOT NULL,
    UNIQUE (thread_id, source_key)
);

CREATE INDEX idx_git_events_thread ON git_thread_events (thread_id, ordinal);

CREATE TABLE git_thread_attachments (
    id             TEXT PRIMARY KEY,
    thread_id      TEXT NOT NULL REFERENCES git_threads (id) ON DELETE CASCADE,
    event_id       TEXT REFERENCES git_thread_events (id) ON DELETE SET NULL,
    filename       TEXT NOT NULL,
    blob_hash      TEXT REFERENCES blobs (blake3_hex),
    original_url   TEXT NOT NULL,
    size_bytes     INTEGER,
    status         TEXT NOT NULL DEFAULT 'archived', -- archived|skipped|failed
    skip_reason    TEXT,
    created_at     INTEGER NOT NULL,
    UNIQUE (thread_id, original_url)
);

CREATE INDEX idx_git_attachments_thread ON git_thread_attachments (thread_id);
CREATE INDEX idx_git_attachments_blob ON git_thread_attachments (blob_hash);

CREATE TABLE git_sync_state (
    repo_id        TEXT NOT NULL REFERENCES git_repos (id) ON DELETE CASCADE,
    kind           TEXT NOT NULL, -- repo|issues|pull_requests
    etag           TEXT,
    last_synced_at INTEGER,
    cursor         TEXT,
    last_status    TEXT,
    last_error     TEXT,
    rate_limit_json TEXT,
    PRIMARY KEY (repo_id, kind)
);
