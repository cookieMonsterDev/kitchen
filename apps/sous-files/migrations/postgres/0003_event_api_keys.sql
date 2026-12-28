-- The same change as in ../sqlite/0003_event_api_keys.sql, which explains it.

ALTER TABLE events ADD COLUMN api_key_id TEXT;

UPDATE events SET api_key_id = (SELECT api_key_id FROM uploads WHERE id = events.upload_id)
    WHERE due_at IS NOT NULL;

CREATE INDEX events_api_key_queue ON events (api_key_id, (due_at + 0)) WHERE due_at IS NOT NULL;

CREATE FUNCTION set_event_api_key() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    SELECT api_key_id INTO NEW.api_key_id FROM uploads WHERE id = NEW.upload_id;
    RETURN NEW;
END $$;

CREATE TRIGGER event_is_due BEFORE INSERT OR UPDATE OF due_at ON events
    FOR EACH ROW WHEN (NEW.api_key_id IS NULL) EXECUTE FUNCTION set_event_api_key();
