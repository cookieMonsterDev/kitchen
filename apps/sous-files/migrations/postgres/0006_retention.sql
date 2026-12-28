-- The same change as in ../sqlite/0006_retention.sql, which explains it.

CREATE TABLE pruning (
    id                  TEXT PRIMARY KEY,
    due_at              BIGINT NOT NULL,
    lease_token         TEXT
);

INSERT INTO pruning (id, due_at) VALUES ('records', 0);

CREATE TABLE used_keys (
    bucket              TEXT NOT NULL,
    key                 TEXT NOT NULL,
    PRIMARY KEY (bucket, key)
);

CREATE FUNCTION leave_out_used_key() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM used_keys WHERE bucket = NEW.bucket AND key = NEW.key) THEN
        RETURN NULL;
    END IF;
    RETURN NEW;
END $$;

CREATE TRIGGER key_is_used BEFORE INSERT ON uploads
    FOR EACH ROW EXECUTE FUNCTION leave_out_used_key();

CREATE INDEX process_requests_upload ON process_requests (upload_id);
