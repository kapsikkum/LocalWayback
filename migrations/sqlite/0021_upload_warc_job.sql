-- Remember which WARC indexing job belongs to an upload so retries and status
-- checks do not scan the jobs table by payload.
ALTER TABLE uploads ADD COLUMN warc_job_id TEXT;
