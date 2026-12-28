-- The same change as in ../sqlite/0004_lists.sql, which explains it.

UPDATE events SET api_key_id = (SELECT api_key_id FROM uploads WHERE id = events.upload_id)
    WHERE api_key_id IS NULL;

CREATE INDEX uploads_list ON uploads (api_key_id, status, id);
CREATE INDEX uploads_external_id ON uploads (api_key_id, external_id, id)
    WHERE external_id IS NOT NULL;
CREATE INDEX events_list ON events (api_key_id, status, id);

ALTER TABLE jobs ADD COLUMN api_key_id TEXT;

UPDATE jobs SET api_key_id = (SELECT api_key_id FROM uploads WHERE id = jobs.upload_id);

CREATE FUNCTION set_job_api_key() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    SELECT api_key_id INTO NEW.api_key_id FROM uploads WHERE id = NEW.upload_id;
    RETURN NEW;
END $$;

CREATE TRIGGER job_is_created BEFORE INSERT ON jobs
    FOR EACH ROW WHEN (NEW.api_key_id IS NULL) EXECUTE FUNCTION set_job_api_key();

CREATE INDEX jobs_list ON jobs (api_key_id, status, id);
