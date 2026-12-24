-- See "Database" in docs/decisions.md for the times and flags, and for `due_at` with
-- `lease_token`, which make each table a work queue.

CREATE TABLE uploads (
    id                  TEXT PRIMARY KEY,
    api_key_id          TEXT NOT NULL,
    idempotency_key     TEXT NOT NULL,
    request_hash        TEXT NOT NULL,
    bucket              TEXT NOT NULL,
    object_key          TEXT NOT NULL,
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
    -- Checks started since the bucket last gave an answer.
    tries               INTEGER NOT NULL DEFAULT 0,
    -- 1 while a rejected file still has to be deleted from the bucket.
    deletes_file        INTEGER NOT NULL,
    file                TEXT,
    rejection           TEXT,
    finished_at         INTEGER
) STRICT;

CREATE UNIQUE INDEX uploads_idempotency ON uploads (api_key_id, idempotency_key);
CREATE UNIQUE INDEX uploads_held_key ON uploads (bucket, object_key) WHERE holds_key = 1;
CREATE INDEX uploads_check_queue ON uploads (bucket, check_requested, due_at)
    WHERE due_at IS NOT NULL;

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

CREATE TABLE jobs (
    id                  TEXT PRIMARY KEY,
    upload_id           TEXT NOT NULL REFERENCES uploads (id),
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

CREATE TABLE events (
    id                  TEXT PRIMARY KEY,
    upload_id           TEXT NOT NULL REFERENCES uploads (id),
    type                TEXT NOT NULL,
    payload             TEXT NOT NULL,
    traceparent         TEXT,
    status              TEXT NOT NULL,
    tries               INTEGER NOT NULL,
    due_at              INTEGER,
    lease_token         TEXT,
    last_error          TEXT,
    created_at          INTEGER NOT NULL,
    delivered_at        INTEGER
) STRICT;

CREATE INDEX events_upload ON events (upload_id);
CREATE INDEX events_queue ON events (due_at) WHERE due_at IS NOT NULL;
