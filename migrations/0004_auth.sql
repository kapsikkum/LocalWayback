-- Phase 3 auth: idle session tracking.
--
-- The base schema already has users, sessions and api_tokens. Sessions need a
-- last-seen timestamp so the idle timeout can be enforced independently of the
-- absolute expires_at. Existing rows are backfilled from created_at.

ALTER TABLE sessions ADD COLUMN last_seen_at INTEGER NOT NULL DEFAULT 0;

UPDATE sessions SET last_seen_at = created_at WHERE last_seen_at = 0;

CREATE INDEX idx_sessions_last_seen ON sessions (last_seen_at);
