-- For the lists of the API. "Lists" in the design decisions has the reasons and measurements.

-- 0003 left it out in events that had ended.
UPDATE events SET api_key_id = (SELECT api_key_id FROM uploads WHERE id = events.upload_id)
    WHERE api_key_id IS NULL;

CREATE INDEX uploads_list ON uploads (api_key_id, status, id);
CREATE INDEX uploads_external_id ON uploads (api_key_id, external_id, id)
    WHERE external_id IS NOT NULL;
CREATE INDEX events_list ON events (api_key_id, status, id);

-- That of the upload. The changes to `jobs` come last, because PostgreSQL lets nobody read the table
-- from here to the end.
ALTER TABLE jobs ADD COLUMN api_key_id TEXT;

UPDATE jobs SET api_key_id = (SELECT api_key_id FROM uploads WHERE id = jobs.upload_id);

-- For jobs that an older node creates.
CREATE TRIGGER job_is_created AFTER INSERT ON jobs WHEN NEW.api_key_id IS NULL
BEGIN
    UPDATE jobs SET api_key_id = (SELECT api_key_id FROM uploads WHERE id = NEW.upload_id)
        WHERE id = NEW.id;
END;

CREATE INDEX jobs_list ON jobs (api_key_id, status, id);
