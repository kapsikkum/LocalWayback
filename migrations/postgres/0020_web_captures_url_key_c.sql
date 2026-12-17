-- Range scans over url_key must use bytewise ordering regardless of the
-- database cluster's default collation.
CREATE INDEX IF NOT EXISTS idx_web_captures_url_key_c
    ON web_captures (url_key COLLATE "C", timestamp_14);
