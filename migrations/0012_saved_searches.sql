-- Phase 4: saved searches and token-gated RSS/Atom feeds (§11).
--
-- A saved search is a named query + filter set. Feeds are addressed by a raw
-- token; only its SHA-256 digest is stored, so a database leak does not grant
-- feed access. Revoking a feed clears the digest.

CREATE TABLE saved_searches (
    id               TEXT PRIMARY KEY,
    user_id          TEXT REFERENCES users (id) ON DELETE CASCADE,
    name             TEXT NOT NULL,
    query            TEXT NOT NULL,
    filters_json     TEXT NOT NULL DEFAULT '{}',
    sort             TEXT NOT NULL DEFAULT 'relevance',
    feed_token_hash  TEXT,
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL,
    last_run_at      INTEGER
);

CREATE INDEX idx_saved_searches_user ON saved_searches (user_id, created_at);

-- One feed token per saved search, and no two searches may share one.
CREATE UNIQUE INDEX idx_saved_searches_feed_token
    ON saved_searches (feed_token_hash)
    WHERE feed_token_hash IS NOT NULL;
