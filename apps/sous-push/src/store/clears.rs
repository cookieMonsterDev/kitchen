//! What happens when a user has read messages: what waits ends, and the notifications disappear from the
//! other devices.

use std::collections::{BTreeMap, BTreeSet};

use sqlx::{AnyConnection, Row};

use super::{
    Queue, Store, StoreError, fallback,
    finish::{Change, Deliveries},
    row,
    rows::{DeliveryId, MAX_ROWS, Rows, to_json},
    sql::Sql,
    stop::{Stopping, end_of_wait, not_begun, stopped},
    users::{format_clears, parse_clears},
};
use crate::{
    clears::{self, Clears},
    message::Recipient,
    model::{AppName, Hex, MessageId, Millis, ReplaceId, Status, millis, now},
    reason::Reason,
    story::Story,
    webhooks::EventKind,
};

/// `$1`: a replace ID, `$2`: a user, `$3`: how the user begins in the JSON of recipients, `$4`: now. The
/// newest messages to the user that replace each other, without those that are planned for later. The rows
/// of a key are read without a look at what was read before, so that the limit holds for them.
pub(super) const WITH_KEY: Sql = Sql {
    sqlite: "
        SELECT lower(hex(id)) FROM (
            SELECT id FROM (SELECT message_id AS id FROM deliveries
                WHERE replace_id = unhex($1) AND replace_id IS NOT NULL AND user_id = $2
                ORDER BY message_id DESC LIMIT 100)
            UNION SELECT message_id FROM waiting
            WHERE replace_id = unhex($1) AND replace_id IS NOT NULL AND user_id = $2
                AND reason <> 'scheduled'
            UNION SELECT id FROM open_messages
            WHERE replace_id = unhex($1) AND replace_id IS NOT NULL AND campaign_id IS NULL
                AND (lease IS NOT NULL OR due_at <= $4) AND instr(recipients, $3) > 0)",
    postgres: "
        SELECT encode(id, 'hex') FROM (
            SELECT id FROM (SELECT message_id AS id FROM deliveries
                WHERE replace_id = decode($1, 'hex') AND replace_id IS NOT NULL AND user_id = $2
                ORDER BY message_id DESC LIMIT 100) d
            UNION SELECT message_id FROM waiting
            WHERE replace_id = decode($1, 'hex') AND replace_id IS NOT NULL AND user_id = $2
                AND reason <> 'scheduled'
            UNION SELECT id FROM open_messages
            WHERE replace_id = decode($1, 'hex') AND replace_id IS NOT NULL AND campaign_id IS NULL
                AND (lease IS NOT NULL OR due_at <= $4) AND strpos(recipients, $3) > 0) t",
};

/// `$1`: `[id, ...]`. PostgreSQL locks them, so that nobody takes one or counts a result.
pub(super) const LOCK_OPEN: Sql = Sql {
    sqlite: "
        SELECT lower(hex(id)), app, CASE WHEN lease IS NULL THEN 0 ELSE 1 END,
            CASE WHEN due_at IS NULL THEN 0 ELSE 1 END, recipients, nullif(lower(hex(replace_id)), ''),
            CASE WHEN campaign_id IS NULL THEN 0 ELSE 1 END
        FROM open_messages WHERE id IN (SELECT unhex(value) FROM jsonb_each($1))",
    postgres: "
        SELECT encode(id, 'hex'), app, CASE WHEN lease IS NULL THEN 0 ELSE 1 END,
            CASE WHEN due_at IS NULL THEN 0 ELSE 1 END, recipients, encode(replace_id, 'hex'),
            CASE WHEN campaign_id IS NULL THEN 0 ELSE 1 END
        FROM open_messages
        WHERE id = ANY(ARRAY(SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x)))
        ORDER BY id FOR UPDATE",
};

/// `$1`: `[id, ...]`
pub(super) const FINISHED: Sql = Sql {
    sqlite: "
        SELECT lower(hex(id)), app FROM messages
        WHERE id IN (SELECT unhex(value) FROM jsonb_each($1))",
    postgres: "
        SELECT encode(id, 'hex'), app FROM messages
        WHERE id = ANY(ARRAY(SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x)))",
};

/// `$1`: `[message_id, ...]`, `$2`: a user.
pub(super) const DELIVERIES_OF_USER: Sql = Sql {
    sqlite: "
        SELECT lower(hex(message_id)), device_id, status, nullif(lower(hex(replace_id)), '')
        FROM deliveries
        WHERE message_id IN (SELECT unhex(value) FROM jsonb_each($1)) AND user_id = $2",
    postgres: "
        SELECT encode(message_id, 'hex'), device_id, status, encode(replace_id, 'hex') FROM deliveries
        WHERE message_id = ANY(ARRAY(
            SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x))) AND user_id = $2",
};

/// `$1`: `[message_id, ...]`, `$2`: a user.
pub(super) const WAITS_OF_USER: Sql = Sql {
    sqlite: "
        SELECT lower(hex(message_id)), device_id, CASE WHEN lease IS NULL THEN 0 ELSE 1 END
        FROM waiting WHERE message_id IN (SELECT unhex(value) FROM jsonb_each($1)) AND user_id = $2",
    postgres: "
        SELECT encode(message_id, 'hex'), device_id, CASE WHEN lease IS NULL THEN 0 ELSE 1 END
        FROM waiting WHERE message_id = ANY(ARRAY(
            SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x))) AND user_id = $2
        FOR UPDATE",
};

/// `$1`: `[message_id, ...]`, `$2`: a user, `$3`: the time. Only what a provider accepted can be read. The
/// answer has the messages that nobody had reported before.
pub(super) const MARK_READ: Sql = Sql {
    sqlite: "
        UPDATE deliveries SET read_at = $3
        WHERE message_id IN (SELECT unhex(value) FROM jsonb_each($1)) AND user_id = $2
            AND status = 1 AND read_at IS NULL
        RETURNING lower(hex(message_id))",
    postgres: "
        UPDATE deliveries SET read_at = $3
        WHERE message_id = ANY(ARRAY(
            SELECT decode(x, 'hex') FROM jsonb_array_elements_text($1::jsonb) r(x))) AND user_id = $2
            AND status = 1 AND read_at IS NULL
        RETURNING encode(message_id, 'hex')",
};

/// `$1`: `[[replace_id, message_id], ...]`, `$2`: a user, `$3`: how the user begins in the JSON of
/// recipients, `$4`: now. Those messages for which the user has a newer one with the same key. One that is
/// planned for later does not count, because it replaces nothing yet.
pub(super) const REPLACED_BY_NEWER: Sql = Sql {
    sqlite: "
        SELECT r.value->>1 FROM jsonb_each($1) r
        WHERE EXISTS (SELECT 1 FROM deliveries n WHERE n.replace_id = unhex(r.value->>0)
                AND n.replace_id IS NOT NULL AND n.user_id = $2 AND n.message_id > unhex(r.value->>1)
                AND n.status = 1)
            OR EXISTS (SELECT 1 FROM waiting n WHERE n.replace_id = unhex(r.value->>0)
                AND n.replace_id IS NOT NULL AND n.user_id = $2 AND n.message_id > unhex(r.value->>1)
                AND n.reason <> 'scheduled')
            OR EXISTS (SELECT 1 FROM open_messages n WHERE n.replace_id = unhex(r.value->>0)
                AND n.replace_id IS NOT NULL AND n.campaign_id IS NULL AND n.id > unhex(r.value->>1)
                AND (n.lease IS NOT NULL OR n.due_at <= $4) AND instr(n.recipients, $3) > 0)",
    postgres: "
        SELECT r.v->>1 FROM jsonb_array_elements($1::jsonb) r(v)
        WHERE EXISTS (SELECT 1 FROM deliveries n WHERE n.replace_id = ANY(ARRAY[decode(r.v->>0, 'hex')])
                AND n.replace_id IS NOT NULL AND n.user_id = $2
                AND n.message_id > decode(r.v->>1, 'hex') AND n.status = 1 OFFSET 0)
            OR EXISTS (SELECT 1 FROM waiting n WHERE n.replace_id = ANY(ARRAY[decode(r.v->>0, 'hex')])
                AND n.replace_id IS NOT NULL AND n.user_id = $2
                AND n.message_id > decode(r.v->>1, 'hex') AND n.reason <> 'scheduled' OFFSET 0)
            OR EXISTS (SELECT 1 FROM open_messages n
                WHERE n.replace_id = ANY(ARRAY[decode(r.v->>0, 'hex')])
                AND n.replace_id IS NOT NULL AND n.campaign_id IS NULL
                AND n.id > decode(r.v->>1, 'hex') AND (n.lease IS NOT NULL OR n.due_at <= $4)
                AND strpos(n.recipients, $3) > 0 OFFSET 0)",
};

/// `$1`: app, `$2`: user, `$3`: name of a counter.
pub(super) const DELETE_COUNTER: Sql =
    Sql::same("DELETE FROM user_counters WHERE app = $1 AND user_id = $2 AND name = $3");

/// `$1`: app, `$2`: user. Makes the row if there is none, and locks it, so that two reports at the same
/// time both stay.
pub(super) const HOLD_CLEARS: Sql = Sql::same(
    "
        INSERT INTO users (app, user_id) VALUES ($1, $2)
        ON CONFLICT (app, user_id) DO UPDATE SET app = excluded.app
        RETURNING clears",
);

/// `$1`: `[[app, user_id], ...]`
pub(super) const LOCK_CLEARS: Sql = Sql {
    sqlite: "
        SELECT u.app, u.user_id, u.clears FROM jsonb_each($1) r
        CROSS JOIN users u ON u.app = r.value->>0 AND u.user_id = r.value->>1",
    postgres: "
        SELECT u.app, u.user_id, u.clears FROM jsonb_array_elements($1::jsonb) r(v)
        JOIN users u ON u.app = ANY(ARRAY[r.v->>0]) AND u.user_id = r.v->>1
        ORDER BY u.app, u.user_id FOR UPDATE OF u",
};

/// `$1`: `[[app, user_id, clears, old_at], ...]`
pub(super) const STORE_CLEARS: Sql = Sql {
    sqlite: "
        UPDATE users SET clears = r.value->>2, old_at = max(coalesce(old_at, 0), r.value->>3)
        FROM jsonb_each($1) r
        WHERE users.app = r.value->>0 AND users.user_id = r.value->>1",
    postgres: "
        UPDATE users SET clears = r.v->>2, old_at = greatest(coalesce(old_at, 0), (r.v->>3)::bigint)
        FROM jsonb_array_elements($1::jsonb) r(v)
        WHERE users.app = ANY(ARRAY[r.v->>0]) AND users.user_id = r.v->>1",
};

#[cfg(test)]
pub(super) const PLANS: &[(super::sql::PlanKind, Sql)] = &[
    (super::sql::PlanKind::Batch, WITH_KEY),
    (super::sql::PlanKind::Batch, LOCK_OPEN),
    (super::sql::PlanKind::Batch, FINISHED),
    (super::sql::PlanKind::Batch, DELIVERIES_OF_USER),
    (super::sql::PlanKind::Batch, WAITS_OF_USER),
    (super::sql::PlanKind::Batch, MARK_READ),
    (super::sql::PlanKind::Batch, REPLACED_BY_NEWER),
    (super::sql::PlanKind::Batch, DELETE_COUNTER),
    (super::sql::PlanKind::Batch, HOLD_CLEARS),
    (super::sql::PlanKind::Batch, LOCK_CLEARS),
    (super::sql::PlanKind::Batch, STORE_CLEARS),
];

/// Which messages a user has read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WhatWasRead {
    Messages(BTreeSet<MessageId>),
    /// Those that a node was sending when the user reported them, for a second look.
    Held(BTreeSet<MessageId>),
    /// The messages that replace each other, unless they are planned for later. For a group, with the name
    /// of its counter.
    Replacing {
        id: ReplaceId,
        counter: Option<Box<str>>,
    },
}

/// The report that a user has read messages.
#[derive(Clone, Debug)]
pub struct ReadReport {
    pub app: AppName,
    pub user: Box<str>,
    pub what: WhatWasRead,
    pub at: Millis,
    /// Whether the app clears notifications everywhere.
    pub clears: bool,
}

/// What a [`ReadReport`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadOutcome {
    /// Deliveries that no longer go out.
    pub stopped: u64,
    /// Notifications that the next one clears.
    pub cleared: u32,
    /// Messages that a node sends to the user right now. Only a later report about them can mark them.
    pub held: BTreeSet<MessageId>,
    /// All that the devices of the user should clear now, the newest first. Empty when no notification was
    /// read that nobody had reported before.
    pub to_clear: Vec<ReplaceId>,
}

/// An open message for the user.
struct Open {
    is_held: bool,
    is_due: bool,
    recipients: Vec<Recipient>,
    replace_id: Option<ReplaceId>,
}

/// What is known about a message for the user.
#[derive(Default)]
struct Known {
    open: Option<Open>,
    /// The devices with a row.
    begun: BTreeSet<Box<str>>,
    waits: Vec<Box<str>>,
    /// Whether a node sends it to the user now.
    is_held: bool,
    /// What the notification replaces. Set when a provider accepted it.
    shown: Option<ReplaceId>,
}

impl Known {
    /// Whether the node that holds the message may still have to do something for the user.
    fn is_sent_now(&self, user: &str) -> bool {
        let has_all = |open: &Open| {
            let mut of_user = open.recipients.iter().filter(|it| &*it.user == user);
            // An empty device is the end for the whole user.
            self.begun.contains("")
                || of_user.all(|it| it.device.as_ref().is_some_and(|it| self.begun.contains(it)))
        };
        let open = self.open.as_ref().filter(|open| open.is_held);
        open.is_some_and(|open| !has_all(open))
    }
}

/// Messages by what the store knows about them.
#[derive(Default)]
struct Found {
    /// Those of the app for the user.
    known: BTreeMap<MessageId, Known>,
    /// What replaces batches of campaigns. They have no records for each user, so nobody knows whether the
    /// user got one.
    of_campaigns: Vec<ReplaceId>,
}

impl Store {
    /// Ends what waits, notes the time, and remembers the notifications for the other devices. A repeat
    /// does no harm.
    pub async fn mark_read(&self, report: &ReadReport) -> Result<ReadOutcome, StoreError> {
        let input = (self.stopping(), report.clone());
        let write = self
            .writer
            .run(Queue::Other, input, |(stopping, report), connection| {
                Box::pin(stopping.mark_read(connection, report))
            });
        let outcome = write.await?;
        let (status, reason) = (Status::Skipped, Reason::AlreadyRead);
        self.count_ended(&report.app, status, reason, outcome.stopped);
        Ok(outcome)
    }

    /// Forgets notifications that are shown again, with the time when they were read. One that was read
    /// since stays.
    pub async fn forget_clears(&self, shown: &BTreeSet<ShownAgain>) -> Result<(), StoreError> {
        let shown: Vec<_> = shown.iter().cloned().collect();
        for part in shown.chunks(MAX_ROWS) {
            let input = (self.stopping(), part.to_vec());
            let write = self
                .writer
                .run(Queue::Other, input, |(stopping, shown), connection| {
                    Box::pin(stopping.forget_clears(connection, shown))
                });
            write.await?;
        }
        Ok(())
    }
}

/// App, user, notification, and when an older one was read.
pub type ShownAgain = (AppName, Box<str>, ReplaceId, Millis);

impl Stopping {
    async fn mark_read(
        &self,
        connection: &mut AnyConnection,
        report: &ReadReport,
    ) -> sqlx::Result<ReadOutcome> {
        let ids = match &report.what {
            WhatWasRead::Messages(ids) | WhatWasRead::Held(ids) => ids.clone(),
            WhatWasRead::Replacing { id, .. } => {
                self.with_key(&mut *connection, report, *id).await?
            }
        };
        let found = self.find(&mut *connection, report, &ids).await?;
        let mut outcome = ReadOutcome::default();
        self.end_all(&mut *connection, report, &found.known, &mut outcome)
            .await?;

        let known = to_json(&found.known.keys().map(|id| id.hex()).collect::<Vec<_>>());
        let mut newly_read = BTreeSet::new();
        if found.known.values().any(|known| known.shown.is_some()) {
            let mark = sqlx::query(MARK_READ.text(self.engine))
                .bind(&known)
                .bind(&*report.user)
                .bind(report.at);
            for row in &mark.fetch_all(&mut *connection).await? {
                newly_read.insert(row::message_id(row, 0)?);
            }
        }
        if self.builder.wants(&report.app, EventKind::MessageFallback) {
            let users = found.known.keys().map(|id| (*id, &*report.user));
            fallback::forget(&mut *connection, self.engine, users).await?;
        }
        if let WhatWasRead::Replacing {
            counter: Some(counter),
            ..
        } = &report.what
        {
            let delete = sqlx::query(DELETE_COUNTER.text(self.engine))
                .bind(&*report.app)
                .bind(&*report.user)
                .bind(&**counter);
            delete.execute(&mut *connection).await?;
        }
        if report.clears {
            self.add_clears(connection, report, &found, &newly_read, &mut outcome)
                .await?;
        }
        Ok(outcome)
    }

    async fn with_key(
        &self,
        connection: &mut AnyConnection,
        report: &ReadReport,
        id: ReplaceId,
    ) -> sqlx::Result<BTreeSet<MessageId>> {
        let digits = Hex::of(&id.0);
        let query = sqlx::query(WITH_KEY.text(self.engine))
            .bind(digits.as_str())
            .bind(&*report.user)
            .bind(start_of(&report.user))
            .bind(report.at);
        let rows = query.fetch_all(connection).await?;
        rows.iter().map(|row| row::message_id(row, 0)).collect()
    }

    /// Reads all about these messages, and locks what is still open.
    async fn find(
        &self,
        connection: &mut AnyConnection,
        report: &ReadReport,
        ids: &BTreeSet<MessageId>,
    ) -> sqlx::Result<Found> {
        let mut found = Found::default();
        if ids.is_empty() {
            return Ok(found);
        }
        let asked = to_json(&ids.iter().map(|id| id.hex()).collect::<Vec<_>>());
        let mut stored = BTreeSet::new();
        let open = sqlx::query(LOCK_OPEN.text(self.engine)).bind(&asked);
        for row in &open.fetch_all(&mut *connection).await? {
            let id = row::message_id(row, 0)?;
            stored.insert(id);
            // Nobody can say for whom one is that cannot be read. It ends by itself.
            let Ok(recipients) = row::json::<Vec<Recipient>>(row, 4) else {
                continue;
            };
            let is_for_user = recipients.iter().any(|it| it.user == report.user);
            if row.try_get::<&str, _>(1)? != &*report.app || !is_for_user {
                continue;
            }
            let replace_id = row::optional_message_id(row, 5)?.map(ReplaceId::from);
            if row::number::<i64>(row, 6)? == 1 {
                let shown = replace_id.unwrap_or_else(|| id.into());
                found.of_campaigns.push(shown);
                continue;
            }
            let open = Open {
                is_held: row::number::<i64>(row, 2)? == 1,
                is_due: row::number::<i64>(row, 3)? == 1,
                recipients,
                replace_id,
            };
            let known = Known {
                open: Some(open),
                ..Known::default()
            };
            found.known.insert(id, known);
        }
        if stored.len() < ids.len() {
            let finished = sqlx::query(FINISHED.text(self.engine)).bind(&asked);
            for row in &finished.fetch_all(&mut *connection).await? {
                let id = row::message_id(row, 0)?;
                stored.insert(id);
                if row.try_get::<&str, _>(1)? == &*report.app {
                    found.known.insert(id, Known::default());
                }
            }
        }
        // A batch of a campaign leaves no record. One that was held was not one, so it was erased.
        let is_new = matches!(report.what, WhatWasRead::Messages(_));
        let unknown = ids.difference(&stored).filter(|_| is_new);
        found
            .of_campaigns
            .extend(unknown.map(|id| ReplaceId::from(*id)));
        if found.known.is_empty() {
            return Ok(found);
        }

        let query = sqlx::query(DELIVERIES_OF_USER.text(self.engine));
        let deliveries = query.bind(&asked).bind(&*report.user);
        for row in &deliveries.fetch_all(&mut *connection).await? {
            let id = row::message_id(row, 0)?;
            let Some(known) = found.known.get_mut(&id) else {
                continue;
            };
            known.begun.insert(row::text(row, 1)?);
            if row::number::<i64>(row, 2)? == Status::Accepted.number() {
                let replace_id = row::optional_message_id(row, 3)?;
                known.shown = Some(replace_id.unwrap_or(id).into());
            }
        }
        // Finished messages have none.
        if found.known.values().any(|known| known.open.is_some()) {
            let query = sqlx::query(WAITS_OF_USER.text(self.engine));
            let waits = query.bind(&asked).bind(&*report.user);
            for row in &waits.fetch_all(&mut *connection).await? {
                let id = row::message_id(row, 0)?;
                let Some(known) = found.known.get_mut(&id) else {
                    continue;
                };
                let device = row::text(row, 1)?;
                known.begun.insert(device.clone());
                if row::number::<i64>(row, 2)? == 1 {
                    known.is_held = true;
                } else {
                    known.waits.push(device);
                }
            }
        }
        for known in found.known.values_mut() {
            known.is_held |= known.is_sent_now(&report.user);
        }
        // A message that never named the user.
        let is_for_user = |known: &Known| known.open.is_some() || !known.begun.is_empty();
        found.known.retain(|_, known| is_for_user(known));
        Ok(found)
    }

    /// Ends all that no node holds.
    async fn end_all(
        &self,
        connection: &mut AnyConnection,
        report: &ReadReport,
        known: &BTreeMap<MessageId, Known>,
        outcome: &mut ReadOutcome,
    ) -> sqlx::Result<()> {
        let end = (Status::Skipped, Reason::AlreadyRead, now());
        let mut ended = Deliveries::new();
        let mut waits: Vec<DeliveryId> = Vec::new();
        let mut done = BTreeSet::new();
        for (id, known) in known {
            if known.is_held {
                outcome.held.insert(*id);
            }
            let names = known.waits.iter().map(|device| {
                let user = report.user.clone();
                (*id, user, device.clone())
            });
            waits.extend(names);
            let Some(open) = known
                .open
                .as_ref()
                .filter(|open| open.is_due && !open.is_held)
            else {
                continue;
            };
            let of_user = open.recipients.iter().filter(|it| it.user == report.user);
            let of_user: Vec<_> = of_user.cloned().collect();
            let begun = || known.begun.iter().map(|device| (&*report.user, &**device));
            let rest: Vec<_> = not_begun(&of_user, begun()).collect();
            // When a node has begun with all devices of a user, only it knew which ones are left.
            let is_certain = |it: &Recipient| it.device.is_some() || known.begun.is_empty();
            if of_user.len() == open.recipients.len() && of_user.iter().all(is_certain) {
                done.insert(*id);
            }
            let rest = rest.into_iter().map(|Recipient { user, device }| {
                let device = device.clone().unwrap_or_default();
                end_of_wait(user.clone(), device, None, 0, Story::default(), end)
            });
            ended.insert(*id, rest.collect());
        }
        self.end_waits(&mut *connection, &waits, None, end, &mut ended)
            .await?;
        ended.retain(|id, deliveries| !deliveries.is_empty() || done.contains(id));
        if ended.is_empty() {
            return Ok(());
        }
        let changes = ended.iter().map(|(id, deliveries)| {
            let waited = waits.iter().filter(|(other, ..)| other == id).count();
            let change = Change {
                is_done: done.contains(id),
                ..stopped(deliveries, waited)
            };
            (*id, change)
        });
        let changes = changes.collect();
        self.store(connection, &changes, None, &ended).await?;
        outcome.stopped = ended.values().map(|all| all.len() as u64).sum();
        Ok(())
    }

    /// Remembers what the next notifications of the user clear.
    async fn add_clears(
        &self,
        connection: &mut AnyConnection,
        report: &ReadReport,
        found: &Found,
        newly_read: &BTreeSet<MessageId>,
        outcome: &mut ReadOutcome,
    ) -> sqlx::Result<()> {
        let mut new = Vec::new();
        let mut is_news = !newly_read.is_empty();
        if let WhatWasRead::Replacing { id, .. } = report.what {
            new.push(id);
        } else {
            let replaced = self.replaced_by_newer(&mut *connection, report, found);
            let replaced = replaced.await?;
            // The newest first.
            let shown = found.known.iter().rev().filter_map(|(id, known)| {
                let of_open = known.open.as_ref().filter(|_| known.is_held);
                let of_open = of_open.map(|open| open.replace_id.unwrap_or_else(|| (*id).into()));
                Some((id, known.shown.or(of_open)?))
            });
            let shown: Vec<_> = shown.filter(|(id, _)| !replaced.contains(*id)).collect();
            is_news = shown.iter().any(|(id, _)| newly_read.contains(*id));
            new.extend(shown.into_iter().map(|(_, replaces)| replaces));
            new.extend(&found.of_campaigns);
        }
        new.truncate(clears::MAX);
        if new.is_empty() {
            return Ok(());
        }
        let hold = sqlx::query(HOLD_CLEARS.text(self.engine))
            .bind(&*report.app)
            .bind(&*report.user);
        let row = hold.fetch_one(&mut *connection).await?;
        let stored = parse_clears(&report.app, row.try_get(0)?);
        let clears = clears::merge(stored, &new, report.at, now());
        let is_there = |id: &&ReplaceId| clears.iter().any(|(other, _)| other == *id);
        outcome.cleared = new.iter().filter(is_there).count() as u32;
        let mut rows = Rows::default();
        push_clears(&mut rows, &report.app, &report.user, &clears);
        let store = sqlx::query(STORE_CLEARS.text(self.engine)).bind(rows.text());
        store.execute(connection).await?;
        if is_news {
            outcome.to_clear = clears.into_iter().map(|(id, _)| id).collect();
        }
        Ok(())
    }

    /// Read messages whose notification a newer one has replaced, or is about to. The user has not read
    /// that one, so it has to stay.
    async fn replaced_by_newer(
        &self,
        connection: &mut AnyConnection,
        report: &ReadReport,
        found: &Found,
    ) -> sqlx::Result<BTreeSet<MessageId>> {
        let with_key = found.known.iter().filter_map(|(id, known)| {
            let of_open = known.open.as_ref().and_then(|open| open.replace_id);
            let replaces = known.shown.or(of_open)?;
            (replaces != (*id).into()).then(|| (Hex::of(&replaces.0), id.hex()))
        });
        let with_key = Rows::of(with_key);
        if with_key.is_empty() {
            return Ok(BTreeSet::new());
        }
        let query = sqlx::query(REPLACED_BY_NEWER.text(self.engine))
            .bind(with_key.text())
            .bind(&*report.user)
            .bind(start_of(&report.user))
            .bind(now());
        let rows = query.fetch_all(connection).await?;
        rows.iter().map(|row| row::message_id(row, 0)).collect()
    }

    async fn forget_clears(
        &self,
        connection: &mut AnyConnection,
        shown: &[ShownAgain],
    ) -> sqlx::Result<()> {
        let users: BTreeSet<_> = shown.iter().map(|(app, user, ..)| (&**app, user)).collect();
        let lock = Rows::of(users);
        let lock = sqlx::query(LOCK_CLEARS.text(self.engine)).bind(lock.text());
        let mut rows = Rows::default();
        for row in &lock.fetch_all(&mut *connection).await? {
            let (app, user) = (
                AppName::from(row.try_get::<&str, _>(0)?),
                row::text(row, 1)?,
            );
            let mut clears = parse_clears(&app, row.try_get(2)?);
            let count = clears.len();
            clears.retain(|(id, at)| {
                !shown.iter().any(|(of_app, of_user, shown, read_at)| {
                    (of_app, of_user, shown, read_at) == (&app, &user, id, at)
                })
            });
            if clears.len() < count {
                push_clears(&mut rows, &app, &user, &clears);
            }
        }
        if rows.is_empty() {
            return Ok(());
        }
        let store = sqlx::query(STORE_CLEARS.text(self.engine)).bind(rows.text());
        store.execute(connection).await.map(|_| ())
    }
}

/// Adds a row for [`STORE_CLEARS`].
fn push_clears(rows: &mut Rows, app: &AppName, user: &str, clears: &Clears) {
    let newest = clears.first().map_or(0, |(_, at)| *at);
    let old_at = newest + millis(clears::LIFE);
    rows.push(&(&**app, user, format_clears(clears), old_at));
}

/// How a recipient begins in the column `recipients`, in the form of either database.
fn start_of(user: &str) -> String {
    format!("[{}", to_json(user))
}
