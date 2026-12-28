-- For the deletion of old records. "Retention" in the design decisions has the reasons.

-- One row, which is due when a node should look for old records again.
CREATE TABLE pruning (
    id                  TEXT PRIMARY KEY,
    due_at              INTEGER NOT NULL,
    lease_token         TEXT
) STRICT;

INSERT INTO pruning (id, due_at) VALUES ('records', 0);

-- The keys of completed uploads whose records were deleted. Their files can still be there.
CREATE TABLE used_keys (
    bucket              TEXT NOT NULL,
    key                 TEXT NOT NULL,
    PRIMARY KEY (bucket, key)
) STRICT, WITHOUT ROWID;

-- Leaves a new upload out, as if another one held the key. An older node does not know the table.
CREATE TRIGGER key_is_used BEFORE INSERT ON uploads
    WHEN EXISTS (SELECT 1 FROM used_keys WHERE bucket = NEW.bucket AND key = NEW.key)
BEGIN
    SELECT RAISE(IGNORE);
END;

-- Deleting an upload looks for the rows that refer to it.
CREATE INDEX process_requests_upload ON process_requests (upload_id);
