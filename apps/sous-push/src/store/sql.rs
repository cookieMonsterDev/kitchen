//! The statements of the way of a message. Each works on a whole batch, whose rows are one JSON text.
//! Those of the records are next to the code that runs them.
//!
//! Conditions of partial indexes have literal values, because both databases choose an index before
//! they know the parameters.
//!
//! PostgreSQL compares the first column of an index with `ANY(ARRAY[...])` when it joins a table with the
//! rows of a batch. With `=`, it could also read the whole index and compare each row with all rows of the
//! batch. It plans that when it believes that the table has a few rows, and keeps the plan while the
//! table grows.

use super::engine::Engine;

/// How the plan test checks a statement.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PlanKind {
    /// Writer and loader connections, whose prepared plans are kept across table growth.
    Batch,
    /// API and chore reader connections.
    Reader,
    /// Queue inspection queries that must read only from indexes on SQLite.
    Queue,
    /// Small tables where a full scan is expected.
    SmallTable,
}

/// One statement for both databases.
#[derive(Clone, Copy, Debug)]
pub struct Sql {
    pub sqlite: &'static str,
    pub postgres: &'static str,
}

impl Sql {
    pub const fn same(text: &'static str) -> Self {
        Self {
            sqlite: text,
            postgres: text,
        }
    }

    pub const fn text(self, engine: Engine) -> &'static str {
        match engine {
            Engine::Sqlite => self.sqlite,
            Engine::Postgres => self.postgres,
        }
    }
}

/// `$1`: `[[id, app, lane, what it waits for, due_at, recipients, recipient_count, category, urgency,
/// expires_at, content, replace_id, traceparent, options, accepted_at], ...]`, `$2`: the lease of this
/// node, for those that do not wait. The others get a story with the reason. No row is stored when
/// another node took this one over: nobody would look for rows with its lease again. PostgreSQL locks
/// the node, so that [`RETIRE`] waits for this transaction.
pub const ACCEPT: Sql = Sql {
    sqlite: "
        INSERT INTO open_messages (id, app, lane, lease, due_at, recipients, recipient_count, category,
            urgency, expires_at, content, replace_id, traceparent, options, story)
        SELECT unhex(value->>0), value->>1, value->>2, CASE WHEN value->>3 IS NULL THEN $2 END, value->>4,
            value->5, value->>6, value->>7, value->>8, value->>9, value->10, unhex(value->>11),
            value->>12, nullif(value->13, 'null'),
            '[[\"waiting\",' || (value->>14) || ',\"' || (value->>3) || '\"'
                || CASE WHEN (value->>4) > (value->>14) THEN ',' || (value->>4) ELSE '' END || ']]'
        FROM jsonb_each($1) WHERE EXISTS (SELECT 1 FROM nodes WHERE id = $2 AND lease_until > 0)",
    postgres: "
        INSERT INTO open_messages (id, app, lane, lease, due_at, recipients, recipient_count, category,
            urgency, expires_at, content, replace_id, traceparent, options, story)
        SELECT decode(v->>0, 'hex'), v->>1, (v->>2)::smallint,
            CASE WHEN v->>3 IS NULL THEN $2::bigint END, (v->>4)::bigint, v->>5, (v->>6)::int,
            v->>7, (v->>8)::smallint, (v->>9)::bigint, v->>10, decode(v->>11, 'hex'), v->>12,
            nullif(v->>13, 'null'),
            '[[\"waiting\",' || (v->>14) || ',\"' || (v->>3) || '\"'
                || CASE WHEN (v->>4)::bigint > (v->>14)::bigint THEN ',' || (v->>4) ELSE '' END || ']]'
        FROM jsonb_array_elements($1::jsonb) t(v)
        WHERE EXISTS (SELECT 1 FROM nodes WHERE id = $2::bigint AND lease_until > 0 FOR KEY SHARE)",
};

/// `$1`: `[[key_hash, request_hash, first_id, count], ...]`, sorted by the first one. A key that
/// exists stays as it is.
pub const KEYS: Sql = Sql {
    sqlite: "
        INSERT INTO idempotency_keys (key_hash, request_hash, first_id, count)
        SELECT unhex(value->>0), unhex(value->>1), unhex(value->>2), value->>3
        FROM jsonb_each($1) WHERE true
        ON CONFLICT DO NOTHING",
    postgres: "
        INSERT INTO idempotency_keys (key_hash, request_hash, first_id, count)
        SELECT decode(v->>0, 'hex'), decode(v->>1, 'hex'), decode(v->>2, 'hex'), (v->>3)::int
        FROM jsonb_array_elements($1::jsonb) t(v)
        ON CONFLICT DO NOTHING",
};

/// `$1`: `[key_hash, ...]`. The answer is one text like that of [`KEYS`].
pub const FIND_KEYS: Sql = Sql {
    sqlite: "
        SELECT json_group_array(json_array(lower(hex(k.key_hash)), lower(hex(k.request_hash)),
            lower(hex(k.first_id)), k.count))
        FROM jsonb_each($1) r CROSS JOIN idempotency_keys k ON k.key_hash = unhex(r.value)",
    postgres: "
        SELECT json_agg(json_build_array(encode(k.key_hash, 'hex'), encode(k.request_hash, 'hex'),
            encode(k.first_id, 'hex'), k.count))::text
        FROM jsonb_array_elements_text($1::jsonb) r(x)
        JOIN idempotency_keys k ON k.key_hash = ANY(ARRAY[decode(r.x, 'hex')])",
};

/// `$1`: `[[app, user, device or null], ...]`, `$2`: `1` to include `language` and `time_zone`,
/// `0` to return `NULL` for them so plain messages stay as cheap as Phase 1. The answer is one text,
/// because rows cost three times as much: `[[position in $1, device_id, platform, provider, address,
/// details, removed_at, removed_reason, language, time_zone, registered_at, is_confirmed], ...]`.
/// PostgreSQL answers `NULL` when there is none. SQLite would fail for all of them when the details
/// of one are not JSON.
pub const LOAD: Sql = Sql {
    sqlite: "
        SELECT json_group_array(json_array(r.key, d.device_id, d.platform, d.provider, d.address,
            json(CASE WHEN json_valid(d.details) THEN d.details WHEN d.details IS NOT NULL THEN '{}' END),
            d.removed_at, d.removed_reason,
            CASE WHEN $2 = 1 THEN d.language END,
            CASE WHEN $2 = 1 THEN d.time_zone END,
            d.registered_at,
            CASE WHEN d.confirm_hash IS NULL THEN 1 ELSE 0 END))
        FROM jsonb_each($1) r
        CROSS JOIN devices d ON d.app = r.value->>0 AND d.user_id = r.value->>1
        WHERE r.value->>2 IS NULL OR d.device_id = r.value->>2",
    postgres: "
        SELECT json_agg(json_build_array(r.i - 1, d.device_id, d.platform, d.provider, d.address,
            d.details, d.removed_at, d.removed_reason,
            CASE WHEN $2::int = 1 THEN d.language END,
            CASE WHEN $2::int = 1 THEN d.time_zone END,
            d.registered_at,
            CASE WHEN d.confirm_hash IS NULL THEN 1 ELSE 0 END))::text
        FROM jsonb_array_elements($1::jsonb) WITH ORDINALITY r(v, i)
        JOIN devices d ON d.app = ANY(ARRAY[r.v->>0]) AND d.user_id = r.v->>1
        WHERE r.v->>2 IS NULL OR d.device_id = r.v->>2",
};

/// `$1`: `[message_id, ...]`. The answer is one text: `[[message_id, user_id, device_id], ...]` of the
/// deliveries that ended and those that wait. PostgreSQL answers `NULL` when there is none.
pub const HANDLED_BEFORE: Sql = Sql {
    sqlite: "
        SELECT json_group_array(json_array(lower(hex(message_id)), user_id, device_id)) FROM (
            SELECT message_id, user_id, device_id FROM deliveries
            WHERE message_id IN (SELECT unhex(value) FROM jsonb_each($1))
            UNION ALL SELECT message_id, user_id, device_id FROM waiting
            WHERE message_id IN (SELECT unhex(value) FROM jsonb_each($1)))",
    postgres: "
        WITH ids AS MATERIALIZED (
            SELECT ARRAY(SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x)) AS list)
        SELECT json_agg(json_build_array(encode(message_id, 'hex'), user_id, device_id))::text FROM (
            SELECT message_id, user_id, device_id FROM deliveries
            WHERE message_id = ANY((SELECT list FROM ids)::bytea[])
            UNION ALL SELECT message_id, user_id, device_id FROM waiting
            WHERE message_id = ANY((SELECT list FROM ids)::bytea[])) t",
};

/// `$1`: `[id, ...]`, `$2`: the lease that they must have, or `NULL`. Fewer rows than IDs mean that the
/// lease is lost.
pub const CLOSE: Sql = Sql {
    sqlite: "
        DELETE FROM open_messages
        WHERE id IN (SELECT unhex(value) FROM jsonb_each($1)) AND lease IS $2",
    postgres: "
        DELETE FROM open_messages
        WHERE id = ANY(ARRAY(SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x)))
            AND lease IS NOT DISTINCT FROM $2",
};

/// `$1`: `[[id, app, category, urgency, status, reason, recipients, accepted, failed, stopped,
/// finished_at, story], ...]`
pub const HISTORY: Sql = Sql {
    sqlite: "
        INSERT INTO messages (id, app, category, urgency, status, reason, recipients, accepted, failed,
            stopped, finished_at, story)
        SELECT unhex(value->>0), value->>1, value->>2, value->>3, value->>4, value->>5, value->>6,
            value->>7, value->>8, value->>9, value->>10, value->>11
        FROM jsonb_each($1)",
    postgres: "
        INSERT INTO messages (id, app, category, urgency, status, reason, recipients, accepted, failed,
            stopped, finished_at, story)
        SELECT decode(v->>0, 'hex'), v->>1, v->>2, (v->>3)::smallint, (v->>4)::smallint, v->>5,
            (v->>6)::int, (v->>7)::int, (v->>8)::int, (v->>9)::int, (v->>10)::bigint, v->>11
        FROM jsonb_array_elements($1::jsonb) t(v)",
};

/// `$1`: `[[message_id, user_id, device_id, provider, status, reason, tries, finished_at, took,
/// provider_id, replace_id, story], ...]`
/// Direct WebSocket deliveries (`provider = 8`) are accepted only after the client confirms
/// receipt, so `delivered_at` is set to `finished_at` for accepted socket deliveries.
pub const RESULTS: Sql = Sql {
    sqlite: "
        INSERT INTO deliveries (message_id, user_id, device_id, provider, status, reason, tries,
            finished_at, took, provider_id, replace_id, story, delivered_at)
        SELECT unhex(value->>0), value->>1, value->>2, value->>3, value->>4, value->>5, value->>6,
            value->>7, value->>8, value->>9, unhex(value->>10), value->>11,
            CASE WHEN value->>3 = 8 AND value->>4 = 1 THEN value->>7 END
        FROM jsonb_each($1)",
    postgres: "
        INSERT INTO deliveries (message_id, user_id, device_id, provider, status, reason, tries,
            finished_at, took, provider_id, replace_id, story, delivered_at)
        SELECT decode(v->>0, 'hex'), v->>1, v->>2, (v->>3)::smallint, (v->>4)::smallint, v->>5,
            (v->>6)::int, (v->>7)::bigint, (v->>8)::int, v->>9, decode(v->>10, 'hex'), v->>11,
            CASE WHEN (v->>3)::smallint = 8 AND (v->>4)::smallint = 1 THEN (v->>7)::bigint END
        FROM jsonb_array_elements($1::jsonb) t(v)",
};

/// `$1`: `[[message_id, user_id, device_id, provider, lane, due_at, reason, tries, replace_id, story],
/// ...]`
pub const STORE_WAITS: Sql = Sql {
    sqlite: "
        INSERT INTO waiting (message_id, user_id, device_id, provider, lane, due_at, reason, tries,
            replace_id, story)
        SELECT unhex(value->>0), value->>1, value->>2, value->>3, value->>4, value->>5, value->>6,
            value->>7, unhex(value->>8), value->>9
        FROM jsonb_each($1)",
    postgres: "
        INSERT INTO waiting (message_id, user_id, device_id, provider, lane, due_at, reason, tries,
            replace_id, story)
        SELECT decode(v->>0, 'hex'), v->>1, v->>2, (v->>3)::smallint, (v->>4)::smallint,
            (v->>5)::bigint, v->>6, (v->>7)::int, decode(v->>8, 'hex'), v->>9
        FROM jsonb_array_elements($1::jsonb) t(v)",
};

/// Inserts delayed campaign batches (one per distinct `until` wake-up time) inside the same
/// `record` transaction that marks their positions as `done` in the original batch.
/// `$1`: `[[id_hex, app, due_at, recipients, recipient_count, category, urgency, expires_at,
/// content, replace_id_hex, options, campaign_id_hex, reason, postponed_at], ...]`
pub const INSERT_POSTPONED_BATCHES: Sql = Sql {
    sqlite: "
        INSERT INTO open_messages (id, app, lane, lease, due_at, recipients, recipient_count,
            category, urgency, expires_at, content, replace_id, options, campaign_id, story)
        SELECT unhex(value->>0), value->>1, 2, NULL, value->>2, value->3, value->>4, value->>5,
            value->>6, value->>7, value->8, unhex(value->>9), nullif(value->10, 'null'),
            unhex(value->>11),
            '[[\"waiting\",' || (value->>13) || ',\"' || (value->>12) || '\",'
                || (value->>2) || ']]'
        FROM jsonb_each($1)",
    postgres: "
        INSERT INTO open_messages (id, app, lane, lease, due_at, recipients, recipient_count,
            category, urgency, expires_at, content, replace_id, options, campaign_id, story)
        SELECT decode(v->>0, 'hex'), v->>1, 2::smallint, NULL, (v->>2)::bigint, v->>3,
            (v->>4)::int, v->>5, (v->>6)::smallint, (v->>7)::bigint, v->>8, decode(v->>9, 'hex'),
            nullif(v->>10, 'null'), decode(v->>11, 'hex'),
            '[[\"waiting\",' || (v->>13) || ',\"' || (v->>12) || '\",' || (v->>2) || ']]'
        FROM jsonb_array_elements($1::jsonb) t(v)",
};

/// Ends waits. `$1`: `[[message_id, user_id, device_id], ...]`, `$2`: the lease that they must have, or
/// `NULL`.
pub const END_WAITS: Sql = Sql {
    sqlite: "
        DELETE FROM waiting
        WHERE (message_id, user_id, device_id) IN (
            SELECT unhex(value->>0), value->>1, value->>2 FROM jsonb_each($1)) AND lease IS $2
        RETURNING lower(hex(message_id)), user_id, device_id, provider, tries, story, reason",
    postgres: "
        DELETE FROM waiting USING jsonb_array_elements($1::jsonb) r(v)
        WHERE message_id = ANY(ARRAY[decode(r.v->>0, 'hex')]) AND user_id = r.v->>1
            AND device_id = r.v->>2 AND lease IS NOT DISTINCT FROM $2
        RETURNING encode(message_id, 'hex'), user_id, device_id, provider, tries, story, reason",
};

/// `$1`: `[[id, more waiting, accepted, failed, stopped, 1 when nothing is left besides the rows of
/// waiting, 1 when it must have the lease, compressed done positions to append or null], ...]`, `$2`:
/// the lease of this node. The row lock orders two nodes that end the last two deliveries of a message
/// at the same time. The second column is 1 when the message is finished.
pub const COUNT_RESULTS: Sql = Sql {
    sqlite: "
        UPDATE open_messages SET waiting = waiting + r.value->>1, accepted = accepted + r.value->>2,
            failed = failed + r.value->>3, stopped = stopped + r.value->>4,
            lease = CASE WHEN r.value->>5 THEN NULL ELSE lease END,
            due_at = CASE WHEN r.value->>5 THEN NULL ELSE due_at END,
            done = CASE WHEN r.value->>7 IS NULL THEN done
                ELSE COALESCE(done, '') || (r.value->>7) END
        FROM jsonb_each($1) r
        WHERE open_messages.id = unhex(r.value->>0) AND (r.value->>6 = 0 OR lease = $2)
        RETURNING lower(hex(id)),
            CASE WHEN waiting = 0 AND lease IS NULL AND due_at IS NULL THEN 1 ELSE 0 END, app, lane,
            category, urgency, recipient_count, accepted, failed, stopped, story, traceparent,
            lower(hex(campaign_id)), options",
    postgres: "
        UPDATE open_messages SET waiting = waiting + (r.v->>1)::int, accepted = accepted + (r.v->>2)::int,
            failed = failed + (r.v->>3)::int, stopped = stopped + (r.v->>4)::int,
            lease = CASE WHEN (r.v->>5)::int = 1 THEN NULL ELSE lease END,
            due_at = CASE WHEN (r.v->>5)::int = 1 THEN NULL ELSE due_at END,
            done = CASE WHEN r.v->>7 IS NULL THEN done
                ELSE COALESCE(done, '') || (r.v->>7) END
        FROM jsonb_array_elements($1::jsonb) r(v)
        WHERE open_messages.id = ANY(ARRAY[decode(r.v->>0, 'hex')]) AND ((r.v->>6)::int = 0 OR lease = $2)
        RETURNING encode(id, 'hex'),
            CASE WHEN waiting = 0 AND lease IS NULL AND due_at IS NULL THEN 1 ELSE 0 END, app, lane,
            category, urgency, recipient_count, accepted, failed, stopped, story, traceparent,
            encode(campaign_id, 'hex'), options",
};

/// `$1`: `[message_id, ...]`. The different ends of the deliveries of each.
pub const ENDS: Sql = Sql {
    sqlite: "
        SELECT lower(hex(message_id)), status, reason FROM deliveries
        WHERE message_id IN (SELECT unhex(value) FROM jsonb_each($1))
        GROUP BY message_id, status, reason",
    postgres: "
        SELECT encode(message_id, 'hex'), status, reason FROM deliveries
        WHERE message_id = ANY(ARRAY(
            SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x)))
        GROUP BY message_id, status, reason",
};

/// `$1`: `[id, ...]`, `$2`: the lease of this node. Whether it holds each. PostgreSQL locks them, and so
/// waits for a transaction whose answer was lost.
pub const LOCK: Sql = Sql {
    sqlite: "
        SELECT lower(hex(id)), CASE WHEN lease = $2 THEN 1 ELSE 0 END FROM open_messages
        WHERE id IN (SELECT unhex(value) FROM jsonb_each($1))",
    postgres: "
        SELECT encode(id, 'hex'), CASE WHEN lease = $2 THEN 1 ELSE 0 END FROM open_messages
        WHERE id = ANY(ARRAY(SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x)))
        ORDER BY id FOR UPDATE",
};

/// [`LOCK`] for waits. `$1`: `[[message_id, user_id, device_id], ...]`
pub const LOCK_WAITS: Sql = Sql {
    sqlite: "
        SELECT lower(hex(message_id)), user_id, device_id, CASE WHEN lease = $2 THEN 1 ELSE 0 END
        FROM waiting WHERE (message_id, user_id, device_id) IN (
            SELECT unhex(value->>0), value->>1, value->>2 FROM jsonb_each($1))",
    postgres: "
        SELECT encode(message_id, 'hex'), user_id, device_id, CASE WHEN lease = $2 THEN 1 ELSE 0 END
        FROM jsonb_array_elements($1::jsonb) r(v)
        JOIN waiting ON message_id = ANY(ARRAY[decode(r.v->>0, 'hex')]) AND user_id = r.v->>1
            AND device_id = r.v->>2
        FOR UPDATE OF waiting",
};

/// `$1`: the lease of this node, `$2`: now, `$3`: the limit. PostgreSQL could run a plain subquery with a
/// limit more than once.
macro_rules! take_messages {
    ($lane:literal) => {
        Sql {
            sqlite: concat!(
                "
        UPDATE open_messages SET lease = $1, taken = taken + 1
        WHERE id IN (SELECT id FROM open_messages
            WHERE lease IS NULL AND due_at IS NOT NULL AND lane = ",
                $lane,
                " AND due_at <= $2 ORDER BY due_at LIMIT $3)
            AND EXISTS (SELECT 1 FROM nodes WHERE id = $1 AND lease_until > 0)
        RETURNING lower(hex(id)), app, recipients, category, urgency, expires_at, content,
            lower(hex(replace_id)),
            CASE WHEN waiting + accepted + failed + stopped > 0 OR done IS NOT NULL THEN 1 ELSE 0 END,
            story, traceparent, options, lower(hex(campaign_id)), done"
            ),
            postgres: concat!(
                "
        UPDATE open_messages SET lease = $1, taken = taken + 1
        WHERE id = ANY(ARRAY(SELECT id FROM open_messages
            WHERE lease IS NULL AND due_at IS NOT NULL AND lane = ",
                $lane,
                " AND due_at <= $2 ORDER BY due_at LIMIT $3 FOR UPDATE SKIP LOCKED))
            AND EXISTS (SELECT 1 FROM nodes WHERE id = $1 AND lease_until > 0 FOR KEY SHARE)
        RETURNING encode(id, 'hex'), app, recipients, category, urgency, expires_at, content,
            encode(replace_id, 'hex'),
            CASE WHEN waiting + accepted + failed + stopped > 0 OR done IS NOT NULL THEN 1 ELSE 0 END,
            story, traceparent, options, encode(campaign_id, 'hex'), done"
            ),
        }
    };
}

pub const TAKE_URGENT_MESSAGES: Sql = take_messages!(0);
pub const TAKE_DIRECT_MESSAGES: Sql = take_messages!(1);
pub const TAKE_CAMPAIGN_MESSAGES: Sql = take_messages!(2);

/// `$1`: the lease of this node, `$2`: now, `$3`: the limit. Column 5 is `[app, category, urgency,
/// expires_at, content, replace_id, traceparent, options, campaign_id]` of the message (content as text
/// so that one that is not JSON fails no other row), and column 6 is `provider` (`NULL` for a
/// whole-user wait).
macro_rules! take_waiting {
    ($lane:literal) => {
        Sql {
            sqlite: concat!(
                "
        UPDATE waiting SET lease = $1
        FROM (SELECT message_id AS m, user_id AS u, device_id AS d FROM waiting
            WHERE lease IS NULL AND lane = ",
                $lane,
                " AND due_at <= $2 ORDER BY due_at LIMIT $3) p
        WHERE message_id = p.m AND user_id = p.u AND device_id = p.d
            AND EXISTS (SELECT 1 FROM nodes WHERE id = $1 AND lease_until > 0)
        RETURNING lower(hex(message_id)), user_id, device_id, tries, story,
            (SELECT json_array(o.app, o.category, o.urgency, o.expires_at, o.content,
                lower(hex(o.replace_id)), o.traceparent, o.options, lower(hex(o.campaign_id)))
            FROM open_messages o WHERE o.id = waiting.message_id),
            provider"
            ),
            postgres: concat!(
                "
        WITH p AS MATERIALIZED (SELECT message_id AS m, user_id AS u, device_id AS d FROM waiting
            WHERE lease IS NULL AND lane = ",
                $lane,
                " AND due_at <= $2 ORDER BY due_at LIMIT $3 FOR UPDATE SKIP LOCKED)
        UPDATE waiting SET lease = $1 FROM p
        WHERE message_id = ANY(ARRAY[p.m]) AND user_id = p.u AND device_id = p.d
            AND EXISTS (SELECT 1 FROM nodes WHERE id = $1 AND lease_until > 0 FOR KEY SHARE)
        RETURNING encode(message_id, 'hex'), user_id, device_id, tries, story,
            (SELECT json_build_array(o.app, o.category, o.urgency, o.expires_at, o.content,
                encode(o.replace_id, 'hex'), o.traceparent, o.options,
                encode(o.campaign_id, 'hex'))::text
            FROM open_messages o WHERE o.id = waiting.message_id),
            provider"
            ),
        }
    };
}

pub const TAKE_URGENT_WAITING: Sql = take_waiting!(0);
pub const TAKE_DIRECT_WAITING: Sql = take_waiting!(1);
pub const TAKE_CAMPAIGN_WAITING: Sql = take_waiting!(2);

/// Message, user and device of what messages with the same replace key make obsolete, in both directions:
/// older deliveries that wait and that no node holds, with the app, and those of the asked messages for
/// which a newer one has ended or waits, with `NULL`. An empty device is the whole user. `$1`:
/// `[[replace_id, user_id, device_id or null, message_id, app], ...]`. PostgreSQL does not look into a
/// subquery with an offset. So it finds the rows of each user by their key, and never compares all rows
/// that wait with all asked ones, as it plans to when it believes that few wait.
pub const REPLACED: Sql = Sql {
    sqlite: "
        WITH asked AS MATERIALIZED (
            SELECT unhex(value->>0) AS replace_id, value->>1 AS user_id, value->>2 AS device_id,
                value->>3 AS digits, unhex(value->>3) AS id, value->>4 AS app
            FROM jsonb_each($1))
        SELECT lower(hex(w.message_id)), w.user_id, w.device_id, asked.app
        FROM asked
        CROSS JOIN waiting w ON w.replace_id = asked.replace_id AND w.user_id = asked.user_id
        WHERE w.replace_id IS NOT NULL AND w.lease IS NULL AND w.message_id < asked.id
            AND (asked.device_id IS NULL OR w.device_id = asked.device_id)
        UNION SELECT asked.digits, asked.user_id, n.device_id, NULL
        FROM asked
        CROSS JOIN deliveries n ON n.replace_id = asked.replace_id AND n.user_id = asked.user_id
        WHERE n.replace_id IS NOT NULL AND n.message_id > asked.id
            AND (asked.device_id IS NULL OR n.device_id IN ('', asked.device_id))
        UNION SELECT asked.digits, asked.user_id, n.device_id, NULL
        FROM asked
        CROSS JOIN waiting n ON n.replace_id = asked.replace_id AND n.user_id = asked.user_id
        WHERE n.replace_id IS NOT NULL AND n.message_id > asked.id
            AND (asked.device_id IS NULL OR n.device_id IN ('', asked.device_id))",
    postgres: "
        WITH asked AS MATERIALIZED (
            SELECT decode(v->>0, 'hex') AS replace_id, v->>1 AS user_id, v->>2 AS device_id,
                v->>3 AS digits, decode(v->>3, 'hex') AS id, v->>4 AS app
            FROM jsonb_array_elements($1::jsonb) r(v))
        SELECT encode(w.message_id, 'hex'), asked.user_id, w.device_id, asked.app
        FROM asked CROSS JOIN LATERAL (
            SELECT message_id, device_id, lease FROM waiting
            WHERE replace_id = asked.replace_id AND user_id = asked.user_id OFFSET 0) w
        WHERE w.lease IS NULL AND w.message_id < asked.id
            AND (asked.device_id IS NULL OR w.device_id = asked.device_id)
        UNION SELECT asked.digits, asked.user_id, n.device_id, NULL
        FROM asked CROSS JOIN LATERAL (
            SELECT device_id FROM deliveries
            WHERE replace_id = asked.replace_id AND user_id = asked.user_id
                AND message_id > asked.id OFFSET 0) n
        WHERE asked.device_id IS NULL OR n.device_id IN ('', asked.device_id)
        UNION SELECT asked.digits, asked.user_id, n.device_id, NULL
        FROM asked CROSS JOIN LATERAL (
            SELECT message_id, device_id FROM waiting
            WHERE replace_id = asked.replace_id AND user_id = asked.user_id OFFSET 0) n
        WHERE n.message_id > asked.id
            AND (asked.device_id IS NULL OR n.device_id IN ('', asked.device_id))",
};

/// `$1`: a message, `$2`: its app. PostgreSQL locks it, so that nobody takes it or counts a result.
pub const FIND_OPEN: Sql = Sql {
    sqlite: "
        SELECT CASE WHEN lease IS NULL THEN 0 ELSE 1 END, CASE WHEN due_at IS NULL THEN 0 ELSE 1 END,
            recipients, lower(hex(campaign_id)), done
        FROM open_messages WHERE id = unhex($1) AND app = $2",
    postgres: "
        SELECT CASE WHEN lease IS NULL THEN 0 ELSE 1 END, CASE WHEN due_at IS NULL THEN 0 ELSE 1 END,
            recipients, encode(campaign_id, 'hex'), done
        FROM open_messages WHERE id = decode($1, 'hex') AND app = $2 FOR UPDATE",
};

/// `$1`: a message, `$2`: its app.
pub const FIND_FINISHED: Sql = Sql {
    sqlite: "SELECT 1 FROM messages WHERE id = unhex($1) AND app = $2",
    postgres: "SELECT 1 FROM messages WHERE id = decode($1, 'hex') AND app = $2",
};

/// All that waits of the message `$1`, with whether a node holds it.
pub const FIND_WAITS: Sql = Sql {
    sqlite: "
        SELECT user_id, device_id, CASE WHEN lease IS NULL THEN 0 ELSE 1 END
        FROM waiting WHERE message_id = unhex($1)",
    postgres: "
        SELECT user_id, device_id, CASE WHEN lease IS NULL THEN 0 ELSE 1 END
        FROM waiting WHERE message_id = decode($1, 'hex') FOR UPDATE",
};

pub const NEXT_DUE: Sql = Sql::same(
    "
        SELECT (SELECT min(due_at) FROM open_messages
                WHERE lease IS NULL AND due_at IS NOT NULL AND lane = 0),
            (SELECT min(due_at) FROM open_messages
                WHERE lease IS NULL AND due_at IS NOT NULL AND lane = 1),
            (SELECT min(due_at) FROM open_messages
                WHERE lease IS NULL AND due_at IS NOT NULL AND lane = 2),
            (SELECT min(due_at) FROM waiting WHERE lease IS NULL AND lane = 0),
            (SELECT min(due_at) FROM waiting WHERE lease IS NULL AND lane = 1),
            (SELECT min(due_at) FROM waiting WHERE lease IS NULL AND lane = 2),
            (SELECT min(due_at) FROM chores WHERE lease IS NULL),
            (SELECT min(lease_until) FROM nodes),
            (SELECT min(due_at) FROM campaign_parts WHERE state = 0)",
);

/// What waits without a lease, by table (the same order as in [`crate::telemetry::QueueKind`]) and
/// lane.
pub const QUEUES: Sql = Sql::same(
    "
        SELECT 0, lane, count(*), min(due_at) FROM open_messages
        WHERE lease IS NULL AND due_at IS NOT NULL GROUP BY lane
        UNION ALL SELECT 1, lane, count(*), min(due_at) FROM waiting WHERE lease IS NULL GROUP BY lane
        UNION ALL SELECT 2, lane, count(*), min(due_at) FROM event_batches
        WHERE lease IS NULL AND due_at IS NOT NULL GROUP BY lane",
);

/// `$1`: the new end, `$2`: this node, `$3`: now. No row means that the lease is lost. The answer has the
/// number of other nodes, and the time of the server.
pub const RENEW: Sql = Sql {
    sqlite: "
        UPDATE nodes SET lease_until = $1 WHERE id = $2 AND lease_until > 0
        RETURNING (SELECT count(*) FROM nodes WHERE id <> $2 AND lease_until > $3), NULL",
    postgres: "
        UPDATE nodes SET lease_until = $1 WHERE id = $2 AND lease_until > 0
        RETURNING (SELECT count(*) FROM nodes WHERE id <> $2 AND lease_until > $3),
            (extract(epoch FROM clock_timestamp()) * 1000)::bigint",
};

/// `$1`: a node, `$2`: the time before which its lease must have ended. A late renewal then fails, and so
/// does what would store its lease. PostgreSQL waits for the transactions that already did.
pub const RETIRE: Sql = Sql {
    sqlite: "UPDATE nodes SET lease_until = 0 WHERE id = $1 AND lease_until < $2",
    postgres: "
        UPDATE nodes SET lease_until = 0
        WHERE id = (SELECT id FROM nodes WHERE id = $1 AND lease_until < $2 FOR UPDATE)",
};

/// One page of a table, by its primary key. `$1`: the last ID before it, `$2`: the limit, `$3`: a lease.
/// The answer is the last ID of the page, and `[id, ...]` of the rows with this lease. There is no index
/// on leases, because every message would pay for it.
macro_rules! find_leased {
    ($table:literal) => {
        Sql {
            sqlite: concat!(
                "
        WITH page AS (SELECT lower(hex(id)) AS digits, lease FROM ",
                $table,
                " WHERE id > unhex($1) ORDER BY id LIMIT $2)
        SELECT max(digits), json_group_array(digits) FILTER (WHERE lease = $3) FROM page"
            ),
            postgres: concat!(
                "
        WITH page AS (SELECT encode(id, 'hex') COLLATE \"C\" AS digits, lease FROM ",
                $table,
                " WHERE id > decode($1, 'hex') ORDER BY id LIMIT $2)
        SELECT max(digits), COALESCE(json_agg(digits) FILTER (WHERE lease = $3), '[]')::text FROM page"
            ),
        }
    };
}

pub const FIND_LEASED_MESSAGES: Sql = find_leased!("open_messages");
pub const FIND_LEASED_EVENTS: Sql = find_leased!("event_batches");

/// The same for waits, whose IDs are `[message_id, user_id, device_id]`.
pub const FIND_LEASED_WAITS: Sql = Sql {
    sqlite: "
        WITH page AS MATERIALIZED (
            SELECT json_array(lower(hex(message_id)), user_id, device_id) AS id, lease FROM waiting
            WHERE (message_id, user_id, device_id) > (unhex($1->>0), $1->>1, $1->>2)
            ORDER BY message_id, user_id, device_id LIMIT $2)
        SELECT (SELECT id FROM page LIMIT 1 OFFSET (SELECT count(*) - 1 FROM page)),
            (SELECT json_group_array(json(id)) FROM page WHERE lease = $3)",
    postgres: "
        WITH page AS MATERIALIZED (
            SELECT json_build_array(encode(message_id, 'hex'), user_id, device_id) AS id, lease
            FROM waiting WHERE (message_id, user_id, device_id)
                > (decode($1::jsonb->>0, 'hex'), $1::jsonb->>1, $1::jsonb->>2)
            ORDER BY message_id, user_id, device_id LIMIT $2)
        SELECT (SELECT id::text FROM page OFFSET (SELECT greatest(count(*) - 1, 0) FROM page)),
            (SELECT COALESCE(json_agg(id), '[]')::text FROM page WHERE lease = $3)",
};

/// `$1`: `[id, ...]`, `$2`: when they are due, `$3`: the lease that holds them, `$4`: an entry of their
/// stories, `$5`: 1 when the answer to the same statement was lost. Then those that are due at this time
/// were released already, and this node may have taken them again.
pub const RELEASE: Sql = Sql {
    sqlite: "
        UPDATE open_messages SET lease = NULL, due_at = $2,
            story = CASE WHEN story IS NULL THEN '[' ELSE substr(story, 1, length(story) - 1) || ',' END
                || $4 || ']'
        WHERE id IN (SELECT unhex(value) FROM jsonb_each($1)) AND lease = $3
            AND ($5 = 0 OR due_at IS NOT $2)",
    postgres: "
        UPDATE open_messages SET lease = NULL, due_at = $2,
            story = CASE WHEN story IS NULL THEN '[' ELSE substr(story, 1, length(story) - 1) || ',' END
                || $4::text || ']'
        WHERE id = ANY(ARRAY(SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x)))
            AND lease = $3 AND ($5::int = 0 OR due_at IS DISTINCT FROM $2)",
};

/// [`RELEASE`] for waits, whose reason is the one of the entry. `$1`: `[[message_id, user_id,
/// device_id], ...]`
pub const RELEASE_WAITS: Sql = Sql {
    sqlite: "
        UPDATE waiting SET lease = NULL, due_at = $2, reason = $4->>2,
            story = CASE WHEN story = '[]' THEN '[' ELSE substr(story, 1, length(story) - 1) || ',' END
                || $4 || ']'
        WHERE (message_id, user_id, device_id) IN (
                SELECT unhex(value->>0), value->>1, value->>2 FROM jsonb_each($1))
            AND lease = $3 AND ($5 = 0 OR due_at IS NOT $2)",
    postgres: "
        UPDATE waiting SET lease = NULL, due_at = $2, reason = $4::text::jsonb->>2,
            story = CASE WHEN story = '[]' THEN '[' ELSE substr(story, 1, length(story) - 1) || ',' END
                || $4::text || ']'
        FROM jsonb_array_elements($1::jsonb) r(v)
        WHERE message_id = ANY(ARRAY[decode(r.v->>0, 'hex')]) AND user_id = r.v->>1
            AND device_id = r.v->>2 AND lease = $3 AND ($5::int = 0 OR due_at IS DISTINCT FROM $2)",
};

/// Puts off messages that this node cannot read. `$1`: `[[id, due_at, an entry of the story or null],
/// ...]`, `$2`: the lease of this node.
pub const PUT_OFF: Sql = Sql {
    sqlite: "
        UPDATE open_messages SET lease = NULL, due_at = r.value->>1,
            story = CASE WHEN r.value->>2 IS NULL THEN story WHEN story IS NULL THEN '['
                ELSE substr(story, 1, length(story) - 1) || ',' END
                || COALESCE((r.value->>2) || ']', '')
        FROM jsonb_each($1) r WHERE open_messages.id = unhex(r.value->>0) AND lease = $2",
    postgres: "
        UPDATE open_messages SET lease = NULL, due_at = (r.v->>1)::bigint,
            story = CASE WHEN r.v->>2 IS NULL THEN story WHEN story IS NULL THEN '['
                ELSE substr(story, 1, length(story) - 1) || ',' END
                || COALESCE((r.v->>2) || ']', '')
        FROM jsonb_array_elements($1::jsonb) r(v)
        WHERE open_messages.id = ANY(ARRAY[decode(r.v->>0, 'hex')]) AND lease = $2",
};

/// [`PUT_OFF`] for waits. `$1`: `[[message_id, user_id, device_id, due_at, an entry of the story or
/// null], ...]`, `$2`: the lease of this node, `$3`: the reason.
pub const PUT_OFF_WAITS: Sql = Sql {
    sqlite: "
        UPDATE waiting SET lease = NULL, due_at = r.value->>3, reason = $3,
            story = CASE WHEN r.value->>4 IS NULL THEN story WHEN story = '[]' THEN '['
                ELSE substr(story, 1, length(story) - 1) || ',' END
                || COALESCE((r.value->>4) || ']', '')
        FROM jsonb_each($1) r
        WHERE message_id = unhex(r.value->>0) AND user_id = r.value->>1 AND device_id = r.value->>2
            AND lease = $2",
    postgres: "
        UPDATE waiting SET lease = NULL, due_at = (r.v->>3)::bigint, reason = $3,
            story = CASE WHEN r.v->>4 IS NULL THEN story WHEN story = '[]' THEN '['
                ELSE substr(story, 1, length(story) - 1) || ',' END
                || COALESCE((r.v->>4) || ']', '')
        FROM jsonb_array_elements($1::jsonb) r(v)
        WHERE message_id = ANY(ARRAY[decode(r.v->>0, 'hex')]) AND user_id = r.v->>1
            AND device_id = r.v->>2 AND lease = $2",
};

/// `$1`: `[id, ...]`, `$2`: when they are due, `$3`: the lease that holds them.
pub const RELEASE_EVENTS: Sql = Sql {
    sqlite: "
        UPDATE event_batches SET lease = NULL, due_at = $2
        WHERE id IN (SELECT unhex(value) FROM jsonb_each($1)) AND lease = $3",
    postgres: "
        UPDATE event_batches SET lease = NULL, due_at = $2
        WHERE id = ANY(ARRAY(SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x)))
            AND lease = $3",
};

/// The parameters of [`RELEASE_EVENTS`]. Only for messages that were accepted and never taken, which
/// have no story yet.
pub const RELEASE_ACCEPTED: Sql = Sql {
    sqlite: "
        UPDATE open_messages SET lease = NULL, due_at = $2,
            story = '[[\"waiting\",' || $2 || ',\"server_busy\"]]'
        WHERE id IN (SELECT unhex(value) FROM jsonb_each($1)) AND lease = $3 AND taken = 0
        RETURNING lower(hex(id))",
    postgres: "
        UPDATE open_messages SET lease = NULL, due_at = $2,
            story = '[[\"waiting\",' || $2::bigint || ',\"server_busy\"]]'
        WHERE id = ANY(ARRAY(SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x)))
            AND lease = $3 AND taken = 0
        RETURNING encode(id, 'hex')",
};

/// `$1`: a lease, `$2`: when they are due.
pub const RELEASE_CHORES: Sql =
    Sql::same("UPDATE chores SET lease = NULL, due_at = $2 WHERE lease = $1");

#[cfg(test)]
pub(super) const PLANS: &[(PlanKind, Sql)] = &[
    (PlanKind::Batch, ACCEPT),
    (PlanKind::Batch, KEYS),
    (PlanKind::Batch, FIND_KEYS),
    (PlanKind::Batch, LOAD),
    (PlanKind::Batch, HANDLED_BEFORE),
    (PlanKind::Batch, CLOSE),
    (PlanKind::Batch, HISTORY),
    (PlanKind::Batch, RESULTS),
    (PlanKind::Batch, STORE_WAITS),
    (PlanKind::Batch, INSERT_POSTPONED_BATCHES),
    (PlanKind::Batch, END_WAITS),
    (PlanKind::Batch, COUNT_RESULTS),
    (PlanKind::Batch, ENDS),
    (PlanKind::Batch, LOCK),
    (PlanKind::Batch, LOCK_WAITS),
    (PlanKind::Batch, TAKE_URGENT_MESSAGES),
    (PlanKind::Batch, TAKE_DIRECT_MESSAGES),
    (PlanKind::Batch, TAKE_CAMPAIGN_MESSAGES),
    (PlanKind::Batch, TAKE_URGENT_WAITING),
    (PlanKind::Batch, TAKE_DIRECT_WAITING),
    (PlanKind::Batch, TAKE_CAMPAIGN_WAITING),
    (PlanKind::Batch, REPLACED),
    (PlanKind::Batch, FIND_OPEN),
    (PlanKind::Batch, FIND_FINISHED),
    (PlanKind::Batch, FIND_WAITS),
    (PlanKind::Batch, RENEW),
    (PlanKind::Batch, RETIRE),
    (PlanKind::Batch, RELEASE),
    (PlanKind::Batch, RELEASE_WAITS),
    (PlanKind::Batch, RELEASE_EVENTS),
    (PlanKind::Batch, RELEASE_ACCEPTED),
    (PlanKind::Batch, PUT_OFF),
    (PlanKind::Batch, PUT_OFF_WAITS),
    (PlanKind::Reader, FIND_LEASED_MESSAGES),
    (PlanKind::Reader, FIND_LEASED_WAITS),
    (PlanKind::Reader, FIND_LEASED_EVENTS),
    (PlanKind::Queue, NEXT_DUE),
    (PlanKind::Queue, QUEUES),
    (PlanKind::SmallTable, RELEASE_CHORES),
];
