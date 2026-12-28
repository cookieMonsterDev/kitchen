-- "Database" in the design decisions explains the times, flags and work queues.

CREATE TABLE uploads (
    id                  TEXT PRIMARY KEY,
    api_key_id          TEXT NOT NULL,
    idempotency_key     TEXT NOT NULL,
    request_hash        TEXT NOT NULL,
    bucket              TEXT NOT NULL,
    key                 TEXT NOT NULL,
    -- 1 while no other upload may use the same bucket and key.
    holds_key           INTEGER NOT NULL,
    content_type        TEXT NOT NULL,
    size                INTEGER NOT NULL,
    checksum_sha256     TEXT,
    owner               TEXT NOT NULL,
    external_id         TEXT,
    recipe              TEXT,
    metadata            TEXT NOT NULL,
    traceparent         TEXT,
    multipart           TEXT,
    status              TEXT NOT NULL,
    created_at          INTEGER NOT NULL,
    expires_at          INTEGER NOT NULL,
    checks_end_at       INTEGER NOT NULL,
    due_at              INTEGER,
    -- 1 when a signal arrived during a running check, which may have looked too early.
    check_requested     INTEGER NOT NULL,
    lease_token         TEXT,
    -- Checks started since the last one that did not fail.
    tries               INTEGER NOT NULL DEFAULT 0,
    -- 1 while a rejected file still has to be deleted from the bucket.
    deletes_file        INTEGER NOT NULL,
    -- 1 when the bucket kept the file of a rejected upload.
    is_file_kept        INTEGER,
    file                TEXT,
    rejection           TEXT,
    finished_at         INTEGER,
    -- When the API was asked to delete the file of the upload.
    deleted_at          INTEGER
) STRICT;

CREATE UNIQUE INDEX uploads_idempotency ON uploads (api_key_id, idempotency_key);
CREATE UNIQUE INDEX uploads_held_key ON uploads (bucket, key) WHERE holds_key = 1;
CREATE INDEX uploads_check_queue ON uploads (bucket, check_requested, due_at)
    WHERE due_at IS NOT NULL;
CREATE INDEX uploads_list ON uploads (api_key_id, status, id);
CREATE INDEX uploads_external_id ON uploads (api_key_id, external_id, id)
    WHERE external_id IS NOT NULL;

-- The number of pending uploads. Counting them for each new one would take longer the more
-- there are.
CREATE TABLE waiting_uploads (
    api_key_id          TEXT NOT NULL,
    -- Empty for all owners together.
    owner               TEXT NOT NULL,
    uploads             INTEGER NOT NULL,
    PRIMARY KEY (api_key_id, owner)
) STRICT, WITHOUT ROWID;

CREATE TRIGGER upload_waits AFTER INSERT ON uploads WHEN NEW.status = 'pending'
BEGIN
    INSERT INTO waiting_uploads VALUES (NEW.api_key_id, '', 1), (NEW.api_key_id, NEW.owner, 1)
        ON CONFLICT DO UPDATE SET uploads = uploads + 1;
END;

CREATE TRIGGER upload_ends AFTER UPDATE OF status ON uploads
    WHEN OLD.status = 'pending' AND NEW.status <> 'pending'
BEGIN
    UPDATE waiting_uploads SET uploads = uploads - 1
        WHERE api_key_id = NEW.api_key_id AND owner IN ('', NEW.owner);
    DELETE FROM waiting_uploads
        WHERE api_key_id = NEW.api_key_id AND owner = NEW.owner AND uploads = 0;
END;

-- Completed uploads whose files are being deleted.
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

CREATE TABLE jobs (
    id                  TEXT PRIMARY KEY,
    upload_id           TEXT NOT NULL REFERENCES uploads (id),
    -- That of the upload, for the lists of the API.
    api_key_id          TEXT NOT NULL,
    -- That of the upload, for the queue.
    bucket              TEXT NOT NULL,
    name                TEXT NOT NULL,
    -- The recipe entry as it was when the job was created.
    spec                TEXT NOT NULL,
    -- Jobs of a class share the limit for running ffmpeg.
    class               TEXT NOT NULL,
    status              TEXT NOT NULL,
    attempts            INTEGER NOT NULL,
    due_at              INTEGER,
    lease_token         TEXT,
    outputs             TEXT,
    error               TEXT,
    -- Since when the bucket or the node has kept the job from running.
    blocked_since       INTEGER,
    finished_at         INTEGER
) STRICT;

CREATE UNIQUE INDEX jobs_upload_name ON jobs (upload_id, name);
CREATE INDEX jobs_queue ON jobs (bucket, class, due_at) WHERE due_at IS NOT NULL;
CREATE INDEX jobs_list ON jobs (api_key_id, status, id);

CREATE TABLE events (
    id                  TEXT PRIMARY KEY,
    upload_id           TEXT NOT NULL REFERENCES uploads (id),
    -- That of the upload, for the webhook queues and the lists of the API.
    api_key_id          TEXT NOT NULL,
    type                TEXT NOT NULL,
    payload             TEXT NOT NULL,
    traceparent         TEXT,
    status              TEXT NOT NULL,
    tries               INTEGER NOT NULL,
    due_at              INTEGER,
    lease_token         TEXT,
    last_error          TEXT,
    created_at          INTEGER NOT NULL
) STRICT;

CREATE INDEX events_upload ON events (upload_id);
CREATE INDEX events_queue ON events (due_at) WHERE due_at IS NOT NULL;
-- `due_at + 0` keeps PostgreSQL from using `events_queue` for the events of one API key.
CREATE INDEX events_api_key_queue ON events (api_key_id, due_at + 0) WHERE due_at IS NOT NULL;
CREATE INDEX events_list ON events (api_key_id, status, id);

-- The requests to run a recipe on a completed upload, so that a repeated one starts nothing.
CREATE TABLE process_requests (
    api_key_id          TEXT NOT NULL,
    idempotency_key     TEXT NOT NULL,
    request_hash        TEXT NOT NULL,
    upload_id           TEXT NOT NULL REFERENCES uploads (id),
    PRIMARY KEY (api_key_id, idempotency_key)
) STRICT, WITHOUT ROWID;

-- Deleting an upload looks for the rows that refer to it.
CREATE INDEX process_requests_upload ON process_requests (upload_id);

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

-- Leaves a new upload out, as if another one held the key.
CREATE TRIGGER key_is_used BEFORE INSERT ON uploads
    WHEN EXISTS (SELECT 1 FROM used_keys WHERE bucket = NEW.bucket AND key = NEW.key)
BEGIN
    SELECT RAISE(IGNORE);
END;
