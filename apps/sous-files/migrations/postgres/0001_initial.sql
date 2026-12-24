-- The same schema as in ../sqlite/0001_initial.sql, which explains it.

CREATE TABLE uploads (
    id                  TEXT PRIMARY KEY,
    api_key_id          TEXT NOT NULL,
    idempotency_key     TEXT NOT NULL,
    request_hash        TEXT NOT NULL,
    bucket              TEXT NOT NULL,
    key                 TEXT NOT NULL,
    holds_key           BIGINT NOT NULL,
    content_type        TEXT NOT NULL,
    size                BIGINT NOT NULL,
    checksum_sha256     TEXT,
    owner               TEXT NOT NULL,
    external_id         TEXT,
    recipe              TEXT,
    metadata            TEXT NOT NULL,
    traceparent         TEXT,
    multipart           TEXT,
    status              TEXT NOT NULL,
    created_at          BIGINT NOT NULL,
    expires_at          BIGINT NOT NULL,
    checks_end_at       BIGINT NOT NULL,
    due_at              BIGINT,
    check_requested     BIGINT NOT NULL,
    lease_token         TEXT,
    tries               BIGINT NOT NULL DEFAULT 0,
    deletes_file        BIGINT NOT NULL,
    file                TEXT,
    rejection           TEXT,
    finished_at         BIGINT
);

CREATE UNIQUE INDEX uploads_idempotency ON uploads (api_key_id, idempotency_key);
CREATE UNIQUE INDEX uploads_held_key ON uploads (bucket, key) WHERE holds_key = 1;
CREATE INDEX uploads_check_queue ON uploads (bucket, check_requested, due_at)
    WHERE due_at IS NOT NULL;

CREATE TABLE waiting_uploads (
    api_key_id          TEXT NOT NULL,
    owner               TEXT NOT NULL,
    uploads             BIGINT NOT NULL,
    PRIMARY KEY (api_key_id, owner)
);

CREATE FUNCTION count_waiting_upload() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO waiting_uploads VALUES (NEW.api_key_id, '', 1), (NEW.api_key_id, NEW.owner, 1)
        ON CONFLICT (api_key_id, owner) DO UPDATE SET uploads = waiting_uploads.uploads + 1;
    RETURN NULL;
END $$;

CREATE TRIGGER upload_waits AFTER INSERT ON uploads
    FOR EACH ROW WHEN (NEW.status = 'pending') EXECUTE FUNCTION count_waiting_upload();

CREATE FUNCTION discount_waiting_upload() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    UPDATE waiting_uploads SET uploads = uploads - 1
        WHERE api_key_id = NEW.api_key_id AND owner IN ('', NEW.owner);
    DELETE FROM waiting_uploads
        WHERE api_key_id = NEW.api_key_id AND owner = NEW.owner AND uploads = 0;
    RETURN NULL;
END $$;

CREATE TRIGGER upload_ends AFTER UPDATE OF status ON uploads
    FOR EACH ROW WHEN (OLD.status = 'pending' AND NEW.status <> 'pending')
    EXECUTE FUNCTION discount_waiting_upload();

CREATE TABLE jobs (
    id                  TEXT PRIMARY KEY,
    upload_id           TEXT NOT NULL REFERENCES uploads (id),
    bucket              TEXT NOT NULL,
    name                TEXT NOT NULL,
    spec                TEXT NOT NULL,
    class               TEXT NOT NULL,
    status              TEXT NOT NULL,
    attempts            BIGINT NOT NULL,
    due_at              BIGINT,
    lease_token         TEXT,
    outputs             TEXT,
    error               TEXT,
    blocked_since       BIGINT,
    finished_at         BIGINT
);

CREATE UNIQUE INDEX jobs_upload_name ON jobs (upload_id, name);
CREATE INDEX jobs_queue ON jobs (bucket, class, due_at) WHERE due_at IS NOT NULL;

CREATE TABLE events (
    id                  TEXT PRIMARY KEY,
    upload_id           TEXT NOT NULL REFERENCES uploads (id),
    type                TEXT NOT NULL,
    payload             TEXT NOT NULL,
    traceparent         TEXT,
    status              TEXT NOT NULL,
    tries               BIGINT NOT NULL,
    due_at              BIGINT,
    lease_token         TEXT,
    last_error          TEXT,
    created_at          BIGINT NOT NULL
);

CREATE INDEX events_upload ON events (upload_id);
CREATE INDEX events_queue ON events (due_at) WHERE due_at IS NOT NULL;
