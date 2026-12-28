-- "Database" in the design decisions has the reasons and measurements.

-- That of the upload. An event that has ended gets it when it is redelivered.
ALTER TABLE events ADD COLUMN api_key_id TEXT;

UPDATE events SET api_key_id = (SELECT api_key_id FROM uploads WHERE id = events.upload_id)
    WHERE due_at IS NOT NULL;

-- `events_queue` stays for older nodes, for nodes without named webhooks and to count all events.
-- `due_at + 0` keeps PostgreSQL from using it for the events of one API key.
CREATE INDEX events_api_key_queue ON events (api_key_id, due_at + 0) WHERE due_at IS NOT NULL;

-- For events that an older node records, and for those that are redelivered.
CREATE TRIGGER event_is_recorded AFTER INSERT ON events WHEN NEW.api_key_id IS NULL
BEGIN
    UPDATE events SET api_key_id = (SELECT api_key_id FROM uploads WHERE id = NEW.upload_id)
        WHERE id = NEW.id;
END;

CREATE TRIGGER event_is_due AFTER UPDATE OF due_at ON events WHEN NEW.api_key_id IS NULL
BEGIN
    UPDATE events SET api_key_id = (SELECT api_key_id FROM uploads WHERE id = NEW.upload_id)
        WHERE id = NEW.id;
END;
