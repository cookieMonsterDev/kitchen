-- IDs are UUIDv7 in 16 bytes, times are Unix milliseconds, flags are 0 or 1.

-- One row for each running node. Rows that a node works on hold its ID as their lease.
CREATE TABLE nodes (
    id                  INTEGER PRIMARY KEY,
    lease_until         INTEGER NOT NULL
) STRICT;

-- A removed device stays without its address, so that "why not" can name the reason.
CREATE TABLE devices (
    app                 TEXT NOT NULL,
    user_id             TEXT NOT NULL,
    device_id           TEXT NOT NULL,
    platform            INTEGER NOT NULL,
    provider            INTEGER NOT NULL,
    address             TEXT,
    -- 16 bytes of SHA-256 over app, provider and address.
    address_hash        BLOB,
    -- JSON with what only some providers need: environment, kind of ID, keys.
    details             TEXT,
    language            TEXT,
    time_zone           TEXT,
    app_version         TEXT,
    version_number      INTEGER,
    attributes          TEXT,
    created_at          INTEGER NOT NULL,
    registered_at       INTEGER NOT NULL,
    -- When anything that a rule or a segment reads was different last.
    changed_at          INTEGER NOT NULL,
    removed_at          INTEGER,
    removed_reason      TEXT,
    -- UnifiedPush: set until the device confirmed its endpoint.
    confirm_hash        BLOB,
    PRIMARY KEY (app, user_id, device_id)
) STRICT, WITHOUT ROWID;

CREATE UNIQUE INDEX devices_address ON devices (address_hash) WHERE address_hash IS NOT NULL;
CREATE INDEX devices_removed ON devices (removed_at) WHERE removed_at IS NOT NULL;

-- Accepted messages that are not finished. Only this table holds content.
CREATE TABLE open_messages (
    id                  BLOB PRIMARY KEY,
    app                 TEXT NOT NULL,
    lane                INTEGER NOT NULL,
    lease               INTEGER,
    -- When a message without a lease may be taken. NULL while only rows of `waiting` are left.
    due_at              INTEGER,
    -- JSON: [["user"], ["user", "device"], ...]
    recipients          TEXT NOT NULL,
    recipient_count     INTEGER NOT NULL,
    category            TEXT,
    urgency             INTEGER NOT NULL,
    expires_at          INTEGER NOT NULL,
    content             TEXT NOT NULL,
    -- 16 bytes that make this notification replace another one. NULL is the ID of the message.
    replace_id          BLOB,
    -- How often a node took it from the table.
    taken               INTEGER NOT NULL DEFAULT 0,
    waiting             INTEGER NOT NULL DEFAULT 0,
    accepted            INTEGER NOT NULL DEFAULT 0,
    failed              INTEGER NOT NULL DEFAULT 0,
    stopped             INTEGER NOT NULL DEFAULT 0,
    story               TEXT,
    traceparent         TEXT,
    -- NULL for a direct message; set for a batch of a campaign.
    campaign_id         BLOB,
    -- Of a campaign: the positions in `recipients` that this row does not serve any more.
    done                TEXT,
    -- JSON of optional per-message settings. NULL for a plain message.
    options             TEXT
) STRICT, WITHOUT ROWID;

-- In the indexes of what is due, the lease is always NULL. With it, SQLite counts the rows and finds the
-- first one without reading the table.
CREATE INDEX open_messages_due ON open_messages (lane, due_at, lease)
    WHERE lease IS NULL AND due_at IS NOT NULL;
CREATE INDEX open_messages_campaign ON open_messages (campaign_id) WHERE campaign_id IS NOT NULL;
-- Batches of campaigns have a key for all their users, so nobody looks for them here.
CREATE INDEX open_messages_replace ON open_messages (replace_id)
    WHERE replace_id IS NOT NULL AND campaign_id IS NULL;

-- One device of an open message that has to be tried later. An empty device is the whole user.
CREATE TABLE waiting (
    message_id          BLOB NOT NULL,
    user_id             TEXT NOT NULL,
    device_id           TEXT NOT NULL,
    provider            INTEGER,
    lane                INTEGER NOT NULL,
    lease               INTEGER,
    due_at              INTEGER NOT NULL,
    reason              TEXT NOT NULL,
    tries               INTEGER NOT NULL,
    replace_id          BLOB,
    story               TEXT NOT NULL,
    PRIMARY KEY (message_id, user_id, device_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX waiting_due ON waiting (lane, due_at, lease) WHERE lease IS NULL;
CREATE INDEX waiting_replace ON waiting (replace_id, user_id) WHERE replace_id IS NOT NULL;
CREATE INDEX waiting_offline ON waiting (user_id, device_id) WHERE reason = 'device_offline';

-- Finished messages, without content.
CREATE TABLE messages (
    id                  BLOB PRIMARY KEY,
    app                 TEXT NOT NULL,
    category            TEXT,
    urgency             INTEGER NOT NULL,
    status              INTEGER NOT NULL,
    reason              TEXT,
    recipients          INTEGER NOT NULL,
    accepted            INTEGER NOT NULL,
    failed              INTEGER NOT NULL,
    stopped             INTEGER NOT NULL,
    finished_at         INTEGER NOT NULL,
    story               TEXT
) STRICT, WITHOUT ROWID;

-- The end of a message for one device, or for a user without a device (empty device).
CREATE TABLE deliveries (
    message_id          BLOB NOT NULL,
    user_id             TEXT NOT NULL,
    device_id           TEXT NOT NULL,
    provider            INTEGER,
    status              INTEGER NOT NULL,
    reason              TEXT,
    tries               INTEGER NOT NULL,
    finished_at         INTEGER NOT NULL,
    -- Milliseconds between the last request to the provider and its answer.
    took                INTEGER,
    -- The name that the provider gave the message.
    provider_id         TEXT,
    -- The replace key of its message, so that older ones do not go out after it. NULL when it was replaced
    -- itself, or ended by a request.
    replace_id          BLOB,
    story               TEXT,
    delivered_at        INTEGER,
    opened_at           INTEGER,
    read_at             INTEGER,
    PRIMARY KEY (message_id, user_id, device_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX deliveries_replace ON deliveries (replace_id, user_id, message_id)
    WHERE replace_id IS NOT NULL;

-- One row for each request with an Idempotency-Key.
CREATE TABLE idempotency_keys (
    -- 16 bytes of SHA-256 over app and key.
    key_hash            BLOB PRIMARY KEY,
    request_hash        BLOB NOT NULL,
    first_id            BLOB NOT NULL,
    count               INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

CREATE INDEX idempotency_keys_age ON idempotency_keys (first_id);

-- Events that wait for a webhook, many in one row. A delivered batch is deleted.
CREATE TABLE event_batches (
    id                  BLOB PRIMARY KEY,
    webhook             TEXT NOT NULL,
    lane                INTEGER NOT NULL,
    lease               INTEGER,
    -- NULL when it failed for good.
    due_at              INTEGER,
    tries               INTEGER NOT NULL DEFAULT 0,
    last_error          TEXT,
    event_count         INTEGER NOT NULL,
    body                TEXT NOT NULL
) STRICT, WITHOUT ROWID;

CREATE INDEX event_batches_due ON event_batches (webhook, lane, due_at, lease)
    WHERE lease IS NULL AND due_at IS NOT NULL;

-- Problems of a provider that somebody has to solve.
CREATE TABLE provider_alerts (
    app                 TEXT NOT NULL,
    provider            INTEGER NOT NULL,
    -- The environment of Apple, or the origin of a push service.
    scope               TEXT NOT NULL,
    reason              TEXT NOT NULL,
    since               INTEGER NOT NULL,
    last_at             INTEGER NOT NULL,
    count               INTEGER NOT NULL,
    PRIMARY KEY (app, provider, scope, reason)
) STRICT, WITHOUT ROWID;

-- Users whose data has to go from old rows. Their devices are deleted at once.
CREATE TABLE erasures (
    app                 TEXT NOT NULL,
    user_id             TEXT NOT NULL,
    requested_at        INTEGER NOT NULL,
    PRIMARY KEY (app, user_id)
) STRICT, WITHOUT ROWID;

-- Background work that one node does at a time, such as pruning.
CREATE TABLE chores (
    name                TEXT PRIMARY KEY,
    lease               INTEGER,
    due_at              INTEGER NOT NULL,
    cursor              TEXT
) STRICT, WITHOUT ROWID;

-- Topic subscriptions. An empty device is all devices of the user.
CREATE TABLE subscriptions (
    app                 TEXT NOT NULL,
    topic               TEXT NOT NULL,
    user_id             TEXT NOT NULL,
    device_id           TEXT NOT NULL,
    created_at          INTEGER NOT NULL,
    PRIMARY KEY (app, topic, user_id, device_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX subscriptions_user ON subscriptions (app, user_id);

-- Named audience filters.
CREATE TABLE segments (
    app                 TEXT NOT NULL,
    name                TEXT NOT NULL,
    filter              TEXT NOT NULL,
    updated_at          INTEGER NOT NULL,
    PRIMARY KEY (app, name)
) STRICT, WITHOUT ROWID;

-- Campaigns for an audience. Content is removed once the campaign has ended.
CREATE TABLE campaigns (
    id                  BLOB PRIMARY KEY,
    app                 TEXT NOT NULL,
    name                TEXT,
    audience            TEXT NOT NULL,
    content             TEXT,
    category            TEXT,
    urgency             INTEGER NOT NULL,
    options             TEXT,
    replace_id          BLOB,
    -- Devices a minute for each provider. NULL is no limit.
    speed               INTEGER,
    -- Milliseconds from the start of each part.
    lifetime            INTEGER NOT NULL,
    status              INTEGER NOT NULL,
    started_at          INTEGER,
    finished_at         INTEGER,
    -- When the next campaign.progress event is due. Only a running campaign has it.
    progress_at         INTEGER,
    -- The sum of the counts in the last one, which tells whether something changed.
    progress            INTEGER NOT NULL DEFAULT 0,
    story               TEXT
) STRICT, WITHOUT ROWID;

CREATE INDEX campaigns_app ON campaigns (app, id);
CREATE INDEX campaigns_running ON campaigns (progress_at) WHERE progress_at IS NOT NULL;

-- One part for each provider and local-time moment of a campaign.
CREATE TABLE campaign_parts (
    campaign_id         BLOB NOT NULL,
    number              INTEGER NOT NULL,
    provider            INTEGER NOT NULL,
    -- JSON list of zone names; null in it is "no zone". NULL is every device.
    zones               TEXT,
    starts_at           INTEGER NOT NULL,
    -- Of the next batch: enforces the speed across all nodes.
    due_at              INTEGER NOT NULL,
    -- 0 active, 1 paused, 2 done.
    state               INTEGER NOT NULL,
    reason              TEXT,
    cursor_user         TEXT,
    cursor_device       TEXT,
    batches             INTEGER NOT NULL DEFAULT 0,
    scanned             INTEGER NOT NULL DEFAULT 0,
    devices             INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (campaign_id, number)
) STRICT, WITHOUT ROWID;

CREATE INDEX campaign_parts_due ON campaign_parts (due_at) WHERE state = 0;

CREATE TABLE campaign_counts (
    campaign_id         BLOB NOT NULL,
    status              INTEGER NOT NULL,
    reason              TEXT NOT NULL,
    count               INTEGER NOT NULL,
    PRIMARY KEY (campaign_id, status, reason)
) STRICT, WITHOUT ROWID;

-- One bit for each position of a batch, stored only when a report arrives.
CREATE TABLE campaign_tracking (
    campaign_id         BLOB NOT NULL,
    part                INTEGER NOT NULL,
    batch               INTEGER NOT NULL,
    delivered           BLOB,
    opened              BLOB,
    PRIMARY KEY (campaign_id, part, batch)
) STRICT, WITHOUT ROWID;

-- Only users with preferences, online status or pending clears.
CREATE TABLE users (
    app                 TEXT NOT NULL,
    user_id             TEXT NOT NULL,
    preferences         TEXT,
    online              INTEGER,
    status_at           INTEGER,
    online_until        INTEGER,
    clears              TEXT,
    -- When all but the preferences means nothing any more.
    old_at              INTEGER,
    PRIMARY KEY (app, user_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX users_old ON users (old_at) WHERE old_at IS NOT NULL;

-- Frequency limit and grouping windows.
CREATE TABLE user_counters (
    app                 TEXT NOT NULL,
    user_id             TEXT NOT NULL,
    name                TEXT NOT NULL,
    window_start        INTEGER NOT NULL,
    count               INTEGER NOT NULL,
    last_source         BLOB,
    PRIMARY KEY (app, user_id, name)
) STRICT, WITHOUT ROWID;

CREATE TABLE templates (
    app                 TEXT NOT NULL,
    name                TEXT NOT NULL,
    version             INTEGER NOT NULL,
    languages           TEXT NOT NULL,
    updated_at          INTEGER NOT NULL,
    PRIMARY KEY (app, name)
) STRICT, WITHOUT ROWID;

-- Tokens of Live Activities. The token to start one has an empty name.
CREATE TABLE activities (
    app                 TEXT NOT NULL,
    user_id             TEXT NOT NULL,
    device_id           TEXT NOT NULL,
    kind                TEXT NOT NULL,
    name                TEXT NOT NULL,
    token               TEXT NOT NULL,
    expires_at          INTEGER NOT NULL,
    PRIMARY KEY (app, user_id, device_id, kind, name)
) STRICT, WITHOUT ROWID;

CREATE INDEX activities_name ON activities (app, name) WHERE name <> '';

CREATE TABLE activity_channels (
    app                 TEXT NOT NULL,
    name                TEXT NOT NULL,
    environment         INTEGER NOT NULL,
    channel_id          TEXT NOT NULL,
    stores              INTEGER NOT NULL,
    created_at          INTEGER NOT NULL,
    PRIMARY KEY (app, name, environment)
) STRICT, WITHOUT ROWID;

-- Which node currently holds a direct WebSocket connection for a device.
CREATE TABLE socket_connections (
    app                 TEXT NOT NULL,
    user_id             TEXT NOT NULL,
    device_id           TEXT NOT NULL,
    node                INTEGER NOT NULL,
    PRIMARY KEY (app, user_id, device_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX socket_connections_node ON socket_connections (node);
