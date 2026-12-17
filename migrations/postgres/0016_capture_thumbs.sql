-- Capture titles and thumbnails.
--
-- `title` is parsed from the archived HTML <title>. `thumb_blob_hash` is the
-- BLAKE3 hash of the decoded image resource selected from the page; the image
-- previewer stores the 256px thumbnail under that hash in the derivative cache.

ALTER TABLE web_captures ADD COLUMN thumb_blob_hash TEXT;
ALTER TABLE web_captures ADD COLUMN title TEXT;
