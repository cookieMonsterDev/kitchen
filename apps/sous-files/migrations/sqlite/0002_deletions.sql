-- When the API was asked to delete the file of the upload.
ALTER TABLE uploads ADD COLUMN deleted_at INTEGER;

-- 1 when the bucket kept the file of a rejected upload. It is NULL otherwise, also when an older
-- node rejected the file.
ALTER TABLE uploads ADD COLUMN is_file_kept INTEGER;

-- Completed uploads whose files are being deleted. An older node would drop them from the queue of
-- `uploads`, so they have their own.
CREATE TABLE deletions (
    -- That of the upload.
    id                  TEXT PRIMARY KEY REFERENCES uploads (id),
    -- That of the upload, for the queue.
    bucket              TEXT NOT NULL,
    due_at              INTEGER NOT NULL,
    lease_token         TEXT,
    -- Deletions started since the last one that did not fail.
    tries               INTEGER NOT NULL,
    -- 1 when only the original has to be deleted once more, after the grace period of its URL.
    is_reported         INTEGER NOT NULL
) STRICT;

CREATE INDEX deletions_queue ON deletions (bucket, due_at);
