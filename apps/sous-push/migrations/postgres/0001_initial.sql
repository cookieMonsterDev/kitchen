-- The same schema as in ../sqlite/0001_initial.sql, which explains it.

CREATE TABLE nodes (
    id                  BIGINT PRIMARY KEY,
    lease_until         BIGINT NOT NULL
);

CREATE TABLE devices (
    app                 TEXT COLLATE "C" NOT NULL,
    user_id             TEXT COLLATE "C" NOT NULL,
    device_id           TEXT COLLATE "C" NOT NULL,
    platform            SMALLINT NOT NULL,
    provider            SMALLINT NOT NULL,
    address             TEXT,
    address_hash        BYTEA,
    details             JSONB,
    language            TEXT,
    time_zone           TEXT,
    app_version         TEXT,
    version_number      BIGINT,
    attributes          JSONB,
    created_at          BIGINT NOT NULL,
    registered_at       BIGINT NOT NULL,
    changed_at          BIGINT NOT NULL,
    removed_at          BIGINT,
    removed_reason      TEXT,
    PRIMARY KEY (app, user_id, device_id)
);

-- Without a condition, unlike in SQLite: PostgreSQL would read all of a partial index for a batch when it
-- believes that the table is nearly empty.
CREATE UNIQUE INDEX devices_address ON devices (address_hash);
CREATE INDEX devices_removed ON devices (removed_at) WHERE removed_at IS NOT NULL;

CREATE TABLE open_messages (
    id                  BYTEA PRIMARY KEY,
    app                 TEXT NOT NULL,
    lane                SMALLINT NOT NULL,
    lease               BIGINT,
    due_at              BIGINT,
    recipients          TEXT NOT NULL,
    recipient_count     INTEGER NOT NULL,
    category            TEXT,
    urgency             SMALLINT NOT NULL,
    expires_at          BIGINT NOT NULL,
    content             TEXT NOT NULL,
    replace_id          BYTEA,
    taken               INTEGER NOT NULL DEFAULT 0,
    waiting             INTEGER NOT NULL DEFAULT 0,
    accepted            INTEGER NOT NULL DEFAULT 0,
    failed              INTEGER NOT NULL DEFAULT 0,
    stopped             INTEGER NOT NULL DEFAULT 0,
    story               TEXT,
    traceparent         TEXT
) WITH (
    autovacuum_vacuum_scale_factor = 0,
    autovacuum_vacuum_threshold = 20000
);

CREATE INDEX open_messages_due ON open_messages (lane, due_at)
    WHERE lease IS NULL AND due_at IS NOT NULL;

CREATE TABLE waiting (
    message_id          BYTEA NOT NULL,
    user_id             TEXT COLLATE "C" NOT NULL,
    device_id           TEXT COLLATE "C" NOT NULL,
    provider            SMALLINT,
    lane                SMALLINT NOT NULL,
    lease               BIGINT,
    due_at              BIGINT NOT NULL,
    reason              TEXT NOT NULL,
    tries               INTEGER NOT NULL,
    replace_id          BYTEA,
    story               TEXT NOT NULL,
    PRIMARY KEY (message_id, user_id, device_id)
) WITH (
    autovacuum_vacuum_scale_factor = 0,
    autovacuum_vacuum_threshold = 20000
);

CREATE INDEX waiting_due ON waiting (lane, due_at) WHERE lease IS NULL;
CREATE INDEX waiting_replace ON waiting (replace_id, user_id) WHERE replace_id IS NOT NULL;

CREATE TABLE messages (
    id                  BYTEA PRIMARY KEY,
    app                 TEXT NOT NULL,
    category            TEXT,
    urgency             SMALLINT NOT NULL,
    status              SMALLINT NOT NULL,
    reason              TEXT,
    recipients          INTEGER NOT NULL,
    accepted            INTEGER NOT NULL,
    failed              INTEGER NOT NULL,
    stopped             INTEGER NOT NULL,
    finished_at         BIGINT NOT NULL,
    story               TEXT
);

CREATE TABLE deliveries (
    message_id          BYTEA NOT NULL,
    user_id             TEXT COLLATE "C" NOT NULL,
    device_id           TEXT COLLATE "C" NOT NULL,
    provider            SMALLINT,
    status              SMALLINT NOT NULL,
    reason              TEXT,
    tries               INTEGER NOT NULL,
    finished_at         BIGINT NOT NULL,
    took                INTEGER,
    provider_id         TEXT,
    replace_id          BYTEA,
    story               TEXT,
    PRIMARY KEY (message_id, user_id, device_id)
);

CREATE INDEX deliveries_replace ON deliveries (replace_id, user_id, message_id)
    WHERE replace_id IS NOT NULL;

CREATE TABLE idempotency_keys (
    key_hash            BYTEA PRIMARY KEY,
    request_hash        BYTEA NOT NULL,
    first_id            BYTEA NOT NULL,
    count               INTEGER NOT NULL
);

CREATE INDEX idempotency_keys_age ON idempotency_keys (first_id);

CREATE TABLE event_batches (
    id                  BYTEA PRIMARY KEY,
    webhook             TEXT NOT NULL,
    lane                SMALLINT NOT NULL,
    lease               BIGINT,
    due_at              BIGINT,
    tries               INTEGER NOT NULL DEFAULT 0,
    last_error          TEXT,
    event_count         INTEGER NOT NULL,
    body                TEXT NOT NULL
) WITH (
    autovacuum_vacuum_scale_factor = 0,
    autovacuum_vacuum_threshold = 5000
);

CREATE INDEX event_batches_due ON event_batches (webhook, lane, due_at)
    WHERE lease IS NULL AND due_at IS NOT NULL;

CREATE TABLE provider_alerts (
    app                 TEXT NOT NULL,
    provider            SMALLINT NOT NULL,
    scope               TEXT NOT NULL,
    reason              TEXT NOT NULL,
    since               BIGINT NOT NULL,
    last_at             BIGINT NOT NULL,
    count               BIGINT NOT NULL,
    PRIMARY KEY (app, provider, scope, reason)
);

CREATE TABLE erasures (
    app                 TEXT NOT NULL,
    user_id             TEXT COLLATE "C" NOT NULL,
    requested_at        BIGINT NOT NULL,
    PRIMARY KEY (app, user_id)
);

CREATE TABLE chores (
    name                TEXT PRIMARY KEY,
    lease               BIGINT,
    due_at              BIGINT NOT NULL,
    cursor              TEXT
);
