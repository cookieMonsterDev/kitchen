-- The requests to run a recipe on a completed upload, so that a repeated one starts nothing.
CREATE TABLE process_requests (
    api_key_id          TEXT NOT NULL,
    idempotency_key     TEXT NOT NULL,
    request_hash        TEXT NOT NULL,
    upload_id           TEXT NOT NULL REFERENCES uploads (id),
    PRIMARY KEY (api_key_id, idempotency_key)
) STRICT, WITHOUT ROWID;
