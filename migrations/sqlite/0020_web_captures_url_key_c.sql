-- SQLite's BINARY collation already orders url_key bytewise; the PostgreSQL
-- collation index has no SQLite equivalent. Keep both migration sets aligned.
SELECT 1;
