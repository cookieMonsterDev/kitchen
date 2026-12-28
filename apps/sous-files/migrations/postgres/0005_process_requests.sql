-- The same change as in ../sqlite/0005_process_requests.sql, which explains it.

CREATE TABLE process_requests (
    api_key_id          TEXT NOT NULL,
    idempotency_key     TEXT NOT NULL,
    request_hash        TEXT NOT NULL,
    upload_id           TEXT NOT NULL REFERENCES uploads (id),
    PRIMARY KEY (api_key_id, idempotency_key)
);
