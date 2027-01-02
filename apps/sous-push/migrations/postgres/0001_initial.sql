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
    confirm_hash        BYTEA,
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
    traceparent         TEXT,
    campaign_id         BYTEA,
    done                TEXT,
    options             TEXT
) WITH (
    autovacuum_vacuum_scale_factor = 0,
    autovacuum_vacuum_threshold = 20000
);

CREATE INDEX open_messages_due ON open_messages (lane, due_at)
    WHERE lease IS NULL AND due_at IS NOT NULL;
CREATE INDEX open_messages_campaign ON open_messages (campaign_id) WHERE campaign_id IS NOT NULL;
CREATE INDEX open_messages_replace ON open_messages (replace_id)
    WHERE replace_id IS NOT NULL AND campaign_id IS NULL;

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
CREATE INDEX waiting_offline ON waiting (user_id, device_id) WHERE reason = 'device_offline';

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
    delivered_at        BIGINT,
    opened_at           BIGINT,
    read_at             BIGINT,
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

CREATE TABLE subscriptions (
    app                 TEXT COLLATE "C" NOT NULL,
    topic               TEXT COLLATE "C" NOT NULL,
    user_id             TEXT COLLATE "C" NOT NULL,
    device_id           TEXT COLLATE "C" NOT NULL,
    created_at          BIGINT NOT NULL,
    PRIMARY KEY (app, topic, user_id, device_id)
);

CREATE INDEX subscriptions_user ON subscriptions (app, user_id);

CREATE TABLE segments (
    app                 TEXT COLLATE "C" NOT NULL,
    name                TEXT COLLATE "C" NOT NULL,
    filter              TEXT NOT NULL,
    updated_at          BIGINT NOT NULL,
    PRIMARY KEY (app, name)
);

CREATE TABLE campaigns (
    id                  BYTEA PRIMARY KEY,
    app                 TEXT COLLATE "C" NOT NULL,
    name                TEXT,
    audience            TEXT NOT NULL,
    content             TEXT,
    category            TEXT,
    urgency             SMALLINT NOT NULL,
    options             TEXT,
    replace_id          BYTEA,
    speed               INTEGER,
    lifetime            BIGINT NOT NULL,
    status              SMALLINT NOT NULL,
    started_at          BIGINT,
    finished_at         BIGINT,
    progress_at         BIGINT,
    progress            BIGINT NOT NULL DEFAULT 0,
    story               TEXT
);

CREATE INDEX campaigns_app ON campaigns (app, id);
CREATE INDEX campaigns_running ON campaigns (progress_at) WHERE progress_at IS NOT NULL;

CREATE TABLE campaign_parts (
    campaign_id         BYTEA NOT NULL,
    number              INTEGER NOT NULL,
    provider            SMALLINT NOT NULL,
    zones               TEXT,
    starts_at           BIGINT NOT NULL,
    due_at              BIGINT NOT NULL,
    state               SMALLINT NOT NULL,
    reason              TEXT,
    cursor_user         TEXT COLLATE "C",
    cursor_device       TEXT COLLATE "C",
    batches             INTEGER NOT NULL DEFAULT 0,
    scanned             BIGINT NOT NULL DEFAULT 0,
    devices             BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (campaign_id, number)
);

CREATE INDEX campaign_parts_due ON campaign_parts (due_at) WHERE state = 0;

CREATE TABLE campaign_counts (
    campaign_id         BYTEA NOT NULL,
    status              SMALLINT NOT NULL,
    reason              TEXT NOT NULL,
    count               BIGINT NOT NULL,
    PRIMARY KEY (campaign_id, status, reason)
);

CREATE TABLE campaign_tracking (
    campaign_id         BYTEA NOT NULL,
    part                INTEGER NOT NULL,
    batch               INTEGER NOT NULL,
    delivered           BYTEA,
    opened              BYTEA,
    PRIMARY KEY (campaign_id, part, batch)
);

CREATE TABLE users (
    app                 TEXT COLLATE "C" NOT NULL,
    user_id             TEXT COLLATE "C" NOT NULL,
    preferences         TEXT,
    online              SMALLINT,
    status_at           BIGINT,
    online_until        BIGINT,
    clears              TEXT,
    old_at              BIGINT,
    PRIMARY KEY (app, user_id)
);

CREATE INDEX users_old ON users (old_at) WHERE old_at IS NOT NULL;

CREATE TABLE user_counters (
    app                 TEXT COLLATE "C" NOT NULL,
    user_id             TEXT COLLATE "C" NOT NULL,
    name                TEXT COLLATE "C" NOT NULL,
    window_start        BIGINT NOT NULL,
    count               INTEGER NOT NULL,
    last_source         BYTEA,
    PRIMARY KEY (app, user_id, name)
) WITH (
    autovacuum_vacuum_scale_factor = 0,
    autovacuum_vacuum_threshold = 20000
);

CREATE TABLE templates (
    app                 TEXT COLLATE "C" NOT NULL,
    name                TEXT COLLATE "C" NOT NULL,
    version             INTEGER NOT NULL,
    languages           TEXT NOT NULL,
    updated_at          BIGINT NOT NULL,
    PRIMARY KEY (app, name)
);

CREATE TABLE activities (
    app                 TEXT COLLATE "C" NOT NULL,
    user_id             TEXT COLLATE "C" NOT NULL,
    device_id           TEXT COLLATE "C" NOT NULL,
    kind                TEXT COLLATE "C" NOT NULL,
    name                TEXT COLLATE "C" NOT NULL,
    token               TEXT NOT NULL,
    expires_at          BIGINT NOT NULL,
    PRIMARY KEY (app, user_id, device_id, kind, name)
);

CREATE INDEX activities_name ON activities (app, name) WHERE name <> '';

CREATE TABLE activity_channels (
    app                 TEXT COLLATE "C" NOT NULL,
    name                TEXT COLLATE "C" NOT NULL,
    environment         SMALLINT NOT NULL,
    channel_id          TEXT NOT NULL,
    stores              SMALLINT NOT NULL,
    created_at          BIGINT NOT NULL,
    PRIMARY KEY (app, name, environment)
);

CREATE TABLE socket_connections (
    app                 TEXT COLLATE "C" NOT NULL,
    user_id             TEXT COLLATE "C" NOT NULL,
    device_id           TEXT COLLATE "C" NOT NULL,
    node                BIGINT NOT NULL,
    PRIMARY KEY (app, user_id, device_id)
);

CREATE INDEX socket_connections_node ON socket_connections (node);
