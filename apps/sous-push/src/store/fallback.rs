//! The events `message.fallback`, which tell that a message did not reach its user or was not opened.
//!
//! The event is an event batch from the start. It is due when the time to open the message is over, so it
//! needs no table and no worker of its own, and survives a restart. Its ID comes from the message and the
//! user. Whoever opens or reads the message deletes it. The rows of the user in `deliveries` and `waiting`
//! tell later that there was one, so that no result makes another.

use std::collections::{BTreeMap, BTreeSet};

use sqlx::AnyConnection;

use super::{
    engine::Engine,
    finish::read_end,
    row,
    rows::{Rows, to_json},
    sql::Sql,
};
use crate::{
    message::{Ended, Message},
    model::{AppName, EventBatchId, MessageId, Millis, Status, digest},
    reason::Reason,
    webhooks::{EventBatch, EventBuilder, EventKind, FallbackEvent, batches},
};

/// `$1`: `[[message_id, user_id], ...]`. Returns those of whom a provider answered before, or of whom
/// something ended.
pub(super) const HAD_RESULTS: Sql = Sql {
    sqlite: "
        SELECT r.value->>0, r.value->>1 FROM jsonb_each($1) r
        WHERE EXISTS (SELECT 1 FROM deliveries
                WHERE message_id = unhex(r.value->>0) AND user_id = r.value->>1)
            OR EXISTS (SELECT 1 FROM waiting WHERE message_id = unhex(r.value->>0)
                AND user_id = r.value->>1 AND provider IS NOT NULL)",
    postgres: "
        SELECT r.v->>0, r.v->>1 FROM jsonb_array_elements($1::jsonb) r(v)
        WHERE EXISTS (SELECT 1 FROM deliveries
                WHERE message_id = ANY(ARRAY[decode(r.v->>0, 'hex')]) AND user_id = r.v->>1)
            OR EXISTS (SELECT 1 FROM waiting WHERE message_id = ANY(ARRAY[decode(r.v->>0, 'hex')])
                AND user_id = r.v->>1 AND provider IS NOT NULL)",
};

/// `$1`: `[[id, webhook, lane, count, body, due_at], ...]`
pub(super) const INSERT_FALLBACKS: Sql = Sql {
    sqlite: "
        INSERT INTO event_batches (id, webhook, lane, event_count, body, due_at)
        SELECT unhex(value->>0), value->>1, value->>2, value->>3, value->>4, value->>5
        FROM jsonb_each($1) WHERE true
        ON CONFLICT (id) DO NOTHING",
    postgres: "
        INSERT INTO event_batches (id, webhook, lane, event_count, body, due_at)
        SELECT decode(v->>0, 'hex'), v->>1, (v->>2)::smallint, (v->>3)::int, v->>4, (v->>5)::bigint
        FROM jsonb_array_elements($1::jsonb) t(v)
        ON CONFLICT (id) DO NOTHING",
};

/// `$1`: `[[id, body], ...]`, `$2`: now. An event that a node sends, or tried to send, stays as it is.
pub(super) const HURRY_FALLBACKS: Sql = Sql {
    sqlite:
        "
        UPDATE event_batches SET due_at = $2, body = r.value->>1
        FROM jsonb_each($1) r
        WHERE event_batches.id = unhex(r.value->>0) AND lease IS NULL AND tries = 0 AND due_at > $2",
    postgres: "
        UPDATE event_batches SET due_at = $2, body = r.v->>1
        FROM jsonb_array_elements($1::jsonb) r(v)
        WHERE event_batches.id = ANY(ARRAY[decode(r.v->>0, 'hex')]) AND lease IS NULL AND tries = 0
            AND due_at > $2",
};

/// `$1`: `[id, ...]`
pub(super) const DELETE_FALLBACKS: Sql = super::events::DELETE_EVENTS;

/// `$1`: `[message_id, ...]`. The different ends of the deliveries of each user.
pub(super) const ENDS_OF_USERS: Sql = Sql {
    sqlite: "
        SELECT lower(hex(message_id)), user_id, status, reason FROM deliveries
        WHERE message_id IN (SELECT unhex(value) FROM jsonb_each($1))
        GROUP BY message_id, user_id, status, reason",
    postgres: "
        SELECT encode(message_id, 'hex'), user_id, status, reason FROM deliveries
        WHERE message_id = ANY(ARRAY(
            SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x)))
        GROUP BY message_id, user_id, status, reason",
};

#[cfg(test)]
pub(super) const PLANS: &[(super::sql::PlanKind, Sql)] = &[
    (super::sql::PlanKind::Batch, HAD_RESULTS),
    (super::sql::PlanKind::Batch, INSERT_FALLBACKS),
    (super::sql::PlanKind::Batch, HURRY_FALLBACKS),
    (super::sql::PlanKind::Batch, ENDS_OF_USERS),
];

type End = (Status, Option<Reason>);

/// Whether nothing more is needed for a user of whom a delivery ended like this: the user has seen it, or
/// somebody decided that it is not needed any more.
fn needs_nothing(reason: Reason) -> bool {
    matches!(
        reason,
        Reason::AlreadyRead
            | Reason::UserOnline
            | Reason::ReplacedByNewer
            | Reason::Combined
            | Reason::CancelledByRequest
            | Reason::UserErased
    )
}

/// What the ends of all deliveries of a user mean.
enum Outcome {
    /// Something arrived, so the user has time to open it.
    Arrived,
    /// Nothing arrived, for this reason.
    Missed(Reason),
    NothingNeeded,
}

impl Outcome {
    fn of(ends: &[End]) -> Self {
        if ends.iter().any(|(status, _)| *status == Status::Accepted) {
            return Self::Arrived;
        }
        let mut reasons = ends.iter().filter_map(|(_, reason)| *reason);
        if reasons.any(needs_nothing) {
            return Self::NothingNeeded;
        }
        let failed = ends.iter().find(|(status, _)| *status == Status::Failed);
        let reason = failed.or(ends.first()).and_then(|(_, reason)| *reason);
        // Only a newer version of the server knows another one.
        Self::Missed(reason.unwrap_or(Reason::NotOpened))
    }
}

/// The event of a user, before it is known whether there was one already.
struct Start {
    app: AppName,
    due_at: Millis,
    reason: Reason,
    /// Whether nothing can have come before.
    is_first: bool,
}

/// The events that begin with the results of a transaction.
#[derive(Default)]
pub struct Starts(BTreeMap<(MessageId, Box<str>), Start>);

impl Starts {
    /// The time that the user of a message has to open it, when the app wants to know that.
    fn time_of(builder: &EventBuilder, message: &Message) -> Option<Millis> {
        let after = message.options.as_deref()?.fallback_after?;
        let is_wanted = builder.wants(&message.app, EventKind::MessageFallback);
        is_wanted.then(|| Millis::from(after) * 1000)
    }

    fn add(&mut self, message: &Message, user: &str, due_at: Millis, reason: Reason, first: bool) {
        let start = self.0.entry((message.id, user.into())).or_insert(Start {
            app: message.app.clone(),
            due_at,
            reason,
            is_first: first,
        });
        if due_at < start.due_at {
            (start.due_at, start.reason) = (due_at, reason);
        }
    }

    /// Adds the users of a message of which everything has ended at once.
    pub fn add_finished(&mut self, builder: &EventBuilder, message: &Message, ended: &[Ended]) {
        let Some(time) = Self::time_of(builder, message) else {
            return;
        };
        let mut users: BTreeMap<&str, (Vec<End>, Millis)> = BTreeMap::new();
        for ended in ended {
            let (ends, last) = users.entry(&ended.user).or_default();
            ends.push((ended.status, ended.reason));
            *last = ended.finished_at.max(*last);
        }
        for (user, (ends, last)) in users {
            match Outcome::of(&ends) {
                Outcome::Arrived => {
                    self.add(message, user, last + time, Reason::NotOpened, true);
                }
                Outcome::Missed(reason) => self.add(message, user, last, reason, true),
                Outcome::NothingNeeded => {}
            }
        }
    }

    /// Adds the user of a delivery that ended while others of the message may go on.
    pub fn add_ended(&mut self, builder: &EventBuilder, message: &Message, ended: &Ended) {
        let Some(time) = Self::time_of(builder, message) else {
            return;
        };
        if ended.reason.is_some_and(needs_nothing) {
            return;
        }
        let at = ended.finished_at;
        // Without a device, it is the end for the user. Otherwise, another device may still get it.
        if let Some(reason) = ended.reason.filter(|_| ended.device.is_empty()) {
            self.add(message, &ended.user, at, reason, false);
        } else {
            self.add(message, &ended.user, at + time, Reason::NotOpened, false);
        }
    }

    /// Adds the user of a delivery that waits for a provider.
    pub fn add_wait(&mut self, builder: &EventBuilder, message: &Message, user: &str, now: Millis) {
        if let Some(time) = Self::time_of(builder, message) {
            self.add(message, user, now + time, Reason::NotOpened, false);
        }
    }

    /// Stores the events. Call it while the messages are locked, and before the rows of these results are
    /// stored.
    pub async fn store(
        &self,
        connection: &mut AnyConnection,
        engine: Engine,
        builder: &EventBuilder,
    ) -> sqlx::Result<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        let asked = self.0.iter().filter(|(_, start)| !start.is_first);
        let asked = Rows::of(asked.map(|((id, user), _)| (id.hex(), user)));
        let mut had_results = BTreeSet::new();
        if !asked.is_empty() {
            let query = sqlx::query(HAD_RESULTS.text(engine)).bind(asked.text());
            for row in &query.fetch_all(&mut *connection).await? {
                had_results.insert((row::message_id(row, 0)?, row::text(row, 1)?));
            }
        }
        let new = self.0.iter().filter(|(key, _)| !had_results.contains(key));
        let events = new.filter_map(|((id, user), start)| {
            let Start {
                app,
                due_at,
                reason,
                ..
            } = start;
            event(builder, app, *id, user, *reason, *due_at).map(|event| (event, *due_at))
        });
        let mut rows = Rows::default();
        for (batch, due_at) in events {
            let (id, lane) = (batch.id.hex(), batch.lane.number());
            rows.push(&(id, &batch.webhook, lane, batch.count, body(&batch), due_at));
        }
        if !rows.is_empty() {
            let insert = sqlx::query(INSERT_FALLBACKS.text(engine)).bind(rows.text());
            insert.execute(connection).await?;
        }
        Ok(())
    }
}

/// The event of a user, which is always the same batch. `None` when the app does not want it.
fn event(
    builder: &EventBuilder,
    app: &str,
    id: MessageId,
    user: &str,
    reason: Reason,
    at: Millis,
) -> Option<EventBatch> {
    let event = builder.message_fallback(&FallbackEvent {
        app,
        id,
        user,
        reason,
        at,
    })?;
    let mut batch = batches(vec![event], at).pop()?;
    batch.id = event_id(id, user);
    Some(batch)
}

fn body(batch: &EventBatch) -> &str {
    str::from_utf8(&batch.body).expect("JSON is UTF-8")
}

/// It begins with the time of the message, as the IDs of other batches do.
fn event_id(message: MessageId, user: &str) -> EventBatchId {
    const TIME_BYTES: usize = 6;
    let mut id = digest(&[b"fallback", &message.0, user.as_bytes()]);
    id[..TIME_BYTES].copy_from_slice(&message.0[..TIME_BYTES]);
    EventBatchId(id)
}

/// Deletes the events of users who opened or read a message.
pub async fn forget(
    connection: &mut AnyConnection,
    engine: Engine,
    users: impl IntoIterator<Item = (MessageId, &str)>,
) -> sqlx::Result<()> {
    let ids: Vec<_> = users
        .into_iter()
        .map(|(message, user)| event_id(message, user).hex())
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let delete = sqlx::query(DELETE_FALLBACKS.text(engine)).bind(to_json(&ids));
    delete.execute(connection).await.map(|_| ())
}

/// Tells of the users whom complete messages did not reach at once, instead of after the time to open them.
/// These are messages with `fallback_after`, with their app.
pub async fn hurry(
    connection: &mut AnyConnection,
    engine: Engine,
    builder: &EventBuilder,
    messages: &BTreeMap<MessageId, &str>,
    now: Millis,
) -> sqlx::Result<()> {
    if messages.is_empty() {
        return Ok(());
    }
    let ids = Rows::of(messages.keys().map(|id| id.hex()));
    let query = sqlx::query(ENDS_OF_USERS.text(engine)).bind(ids.text());
    let mut users: BTreeMap<(MessageId, Box<str>), Vec<End>> = BTreeMap::new();
    for row in &query.fetch_all(&mut *connection).await? {
        let user = (row::message_id(row, 0)?, row::text(row, 1)?);
        users.entry(user).or_default().extend(read_end(row, 2));
    }
    let mut missed = Rows::default();
    let mut unneeded = Vec::new();
    for ((id, user), ends) in &users {
        match Outcome::of(ends) {
            Outcome::Arrived => {}
            Outcome::NothingNeeded => unneeded.push((*id, &**user)),
            Outcome::Missed(reason) => {
                let app = messages[id];
                if let Some(batch) = event(builder, app, *id, user, reason, now) {
                    missed.push(&(batch.id.hex(), body(&batch)));
                }
            }
        }
    }
    if !missed.is_empty() {
        let update = sqlx::query(HURRY_FALLBACKS.text(engine))
            .bind(missed.text())
            .bind(now);
        update.execute(&mut *connection).await?;
    }
    forget(connection, engine, unneeded).await
}
