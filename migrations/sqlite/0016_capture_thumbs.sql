-- Capture titles and thumbnails.
--
-- `title` is parsed from the archived HTML <title>. `thumb_blob_hash` is the
-- BLAKE3 hash of the decoded image resource selected from the page; the image
-- previewer stores the 256px thumbnail under that hash in the derivative cache.
-- `thumb_checked_at` marks captures already tried by a thumbnail pass so the
-- backfill does not retry them on every page.
--
-- `jobs.dedupe_key` gives callers an exact active-queue dedupe identity (for
-- example one listing thumbnail render per item/kind) without scanning payload
-- JSON. The partial unique index only covers queued/running rows so a terminal
-- job frees the key for a later retry.

ALTER TABLE web_captures ADD COLUMN thumb_blob_hash TEXT;
ALTER TABLE web_captures ADD COLUMN title TEXT;
ALTER TABLE web_captures ADD COLUMN thumb_checked_at INTEGER;

ALTER TABLE jobs ADD COLUMN dedupe_key TEXT;
CREATE UNIQUE INDEX idx_jobs_dedupe_active ON jobs (dedupe_key)
    WHERE dedupe_key IS NOT NULL AND status IN ('queued', 'running');
