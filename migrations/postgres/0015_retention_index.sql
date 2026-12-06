-- Keep terminal-job retention from scanning the whole queue.
CREATE INDEX idx_jobs_status_updated ON jobs (status, updated_at);
