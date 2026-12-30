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
    traceparent         TEXT
) STRICT, WITHOUT ROWID;

-- In the indexes of what is due, the lease is always NULL. With it, SQLite counts the rows and finds the
-- first one without reading the table.
CREATE INDEX open_messages_due ON open_messages (lane, due_at, lease)
    WHERE lease IS NULL AND due_at IS NOT NULL;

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
