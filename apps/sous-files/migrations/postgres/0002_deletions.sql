-- The same change as in ../sqlite/0002_deletions.sql, which explains it.

ALTER TABLE uploads ADD COLUMN deleted_at BIGINT;

ALTER TABLE uploads ADD COLUMN is_file_kept BIGINT;

CREATE TABLE deletions (
    id                  TEXT PRIMARY KEY REFERENCES uploads (id),
    bucket              TEXT NOT NULL,
    due_at              BIGINT NOT NULL,
    lease_token         TEXT,
    tries               BIGINT NOT NULL,
    is_reported         BIGINT NOT NULL
);

CREATE INDEX deletions_queue ON deletions (bucket, due_at);
