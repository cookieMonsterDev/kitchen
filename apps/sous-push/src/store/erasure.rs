//! Deletes all that is known about a user. The devices go at once. A pass over the old rows removes
//! the rest, for all users who wait for it.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fmt::{self, Display, Formatter},
    str::FromStr,
};

use serde_json::Value;
use sqlx::{AnyConnection, Row};
use tracing::error;

use super::{
    ChoreGuard, Queue, Store, StoreError,
    campaigns::upsert_campaign_counts,
    events::insert_events,
    finish::{Change, Deliveries, read_campaign_id},
    nodes::GRACE,
    row,
    rows::to_json,
    sql::{FIND_OPEN, Sql},
    stop::Stopping,
};
use crate::{
    campaigns::compact_positions,
    message::{Counts, Positions, Recipient},
    model::{AppName, CampaignId, EventBatchId, MessageId, Millis, Status, millis, now},
    reason::Reason,
    webhooks::batches,
};

/// How many rows of a table a step reads.
const DELIVERIES_PER_STEP: i64 = 1_000;
/// Their rows have the content.
const MESSAGES_PER_STEP: i64 = 200;
/// Each can have 256 KiB.
const EVENT_BATCHES_PER_STEP: i64 = 32;
/// As many as events fit in one batch.
const USERS_PER_STEP: i64 = 500;

/// A pass over the old rows, and where it is. As text, it is the cursor of the chore.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ErasurePass {
    pub began_at: Millis,
    place: Place,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    /// The next page begins at this message.
    Messages(MessageId),
    /// The next page begins after this batch. Batches come after the messages, because each message
    /// that ends can add one.
    EventBatches(EventBatchId),
    /// Only the events `user.erased` are left.
    End,
}

/// What a step did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ErasureStep {
    /// Those of whom nothing is left. Their events `user.erased` are stored.
    pub users: u64,
    /// `None` after the last step. The same pass again, without users who are gone, means that a node
    /// still sends to one.
    pub next: Option<ErasurePass>,
}

impl Display for ErasurePass {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} ", self.began_at)?;
        match self.place {
            Place::Messages(first) => first.fmt(formatter),
            Place::EventBatches(after) => after.fmt(formatter),
            Place::End => formatter.write_str(END),
        }
    }
}

const END: &str = "end";

#[derive(Debug, PartialEq, Eq)]
pub struct InvalidPass;

impl FromStr for ErasurePass {
    type Err = InvalidPass;

    fn from_str(text: &str) -> Result<Self, InvalidPass> {
        let (began_at, place) = text.split_once(' ').ok_or(InvalidPass)?;
        let messages = || place.parse().map(Place::Messages);
        let batches = || place.parse().map(Place::EventBatches);
        Ok(Self {
            began_at: began_at.parse().map_err(|_| InvalidPass)?,
            place: if place == END {
                Place::End
            } else {
                messages().or_else(|_| batches()).map_err(|_| InvalidPass)?
            },
        })
    }
}

/// `$1`: `[[app, user_id], ...]`
macro_rules! erase_user_table {
    ($table:literal) => {
        Sql {
            sqlite: concat!(
                "
        DELETE FROM ",
                $table,
                " WHERE (app, user_id) IN (
            SELECT value->>0, value->>1 FROM jsonb_each($1))"
            ),
            postgres: concat!(
                "
        DELETE FROM ",
                $table,
                " USING jsonb_array_elements($1::jsonb) r(v)
        WHERE app = ANY(ARRAY[r.v->>0]) AND user_id = r.v->>1"
            ),
        }
    };
}

pub(super) const ERASE_DEVICES: Sql = erase_user_table!("devices");
pub(super) const ERASE_SUBSCRIPTIONS: Sql = erase_user_table!("subscriptions");
pub(super) const ERASE_USERS: Sql = erase_user_table!("users");
pub(super) const ERASE_USER_COUNTERS: Sql = erase_user_table!("user_counters");
pub(super) const ERASE_ACTIVITIES: Sql = erase_user_table!("activities");
pub(super) const ERASE_SOCKET_CONNECTIONS: Sql = erase_user_table!("socket_connections");

const ERASE_USER_TABLES: &[Sql] = &[
    ERASE_DEVICES,
    ERASE_SUBSCRIPTIONS,
    ERASE_USERS,
    ERASE_USER_COUNTERS,
    ERASE_ACTIVITIES,
    ERASE_SOCKET_CONNECTIONS,
];

/// `$1` and `$2`: app and user, `$3`: now.
const REQUEST: &str = "
        INSERT INTO erasures (app, user_id, requested_at) VALUES ($1, $2, $3)
        ON CONFLICT (app, user_id) DO UPDATE SET requested_at = excluded.requested_at";

/// `$1`: now. A chore that exists stays as it is, because the time until the next pass counts from the
/// one before. The update locks its row, which [`Store::begin_erasures`] may be about to delete.
const PLAN: &str = "
        INSERT INTO chores (name, due_at) VALUES ('erase', $1)
        ON CONFLICT (name) DO UPDATE SET due_at = chores.due_at";

/// A pass serves the erasures that have this instead of the time of their request. A user who is
/// erased once more meanwhile gets the time again, and waits for the next pass.
const IN_PASS: Millis = 0;

/// `$1`: [`IN_PASS`].
const BEGIN: &str = "UPDATE erasures SET requested_at = $1";

/// `$1`: the first message, `$2`: the end. The answer has where a page of deliveries and one of open
/// messages end, if there are more.
pub(super) const FIND_PAGE_END: Sql = Sql {
    sqlite: "
        SELECT (SELECT lower(hex(message_id)) FROM deliveries WHERE message_id >= $1 AND message_id < $2
                ORDER BY message_id, user_id, device_id LIMIT 1 OFFSET $3),
            (SELECT lower(hex(id)) FROM open_messages WHERE id >= $1 AND id < $2
                ORDER BY id LIMIT 1 OFFSET $4)",
    postgres: "
        SELECT (SELECT encode(message_id, 'hex') FROM deliveries WHERE message_id >= $1 AND message_id < $2
                ORDER BY message_id, user_id, device_id LIMIT 1 OFFSET $3),
            (SELECT encode(id, 'hex') FROM open_messages WHERE id >= $1 AND id < $2
                ORDER BY id LIMIT 1 OFFSET $4)",
};

/// `$1` and `$2`: the first message of a page, and the first one after it. The answer has those of apps
/// with erasures. No function of the database reads the recipients, because it fails for all messages when
/// those of one are damaged.
macro_rules! find_recipients {
    ($id:literal) => {
        concat!(
            "
        SELECT ",
            $id,
            ", app, recipients FROM open_messages o WHERE id >= $1 AND id < $2
            AND EXISTS (SELECT 1 FROM erasures e WHERE e.app = o.app) ORDER BY id"
        )
    };
}

pub(super) const FIND_RECIPIENTS: Sql = Sql {
    sqlite: find_recipients!("lower(hex(id))"),
    postgres: find_recipients!("encode(id, 'hex')"),
};

/// `$1` and `$2`: the first message of a page, and the first one after it. The app is in the message,
/// which is still open when only some of its deliveries have ended.
macro_rules! erased_deliveries {
    ($action:literal, $end:literal) => {
        Sql::same(concat!(
            "
        ",
            $action,
            " FROM deliveries WHERE message_id >= $1 AND message_id < $2
            AND user_id IN (SELECT user_id FROM erasures)
            AND EXISTS (SELECT 1 FROM erasures e WHERE e.user_id = deliveries.user_id
                AND e.app = coalesce(
                    (SELECT app FROM messages m WHERE m.id = deliveries.message_id),
                    (SELECT app FROM open_messages o WHERE o.id = deliveries.message_id)))",
            $end
        ))
    };
}

pub(super) const FIND_DELIVERIES: Sql = erased_deliveries!("SELECT 1", " LIMIT 1");
pub(super) const ERASE_DELIVERIES: Sql = erased_deliveries!("DELETE", "");

/// `$1`: the message, `$2`: `[user, ...]`. The answer has users.
macro_rules! of_users {
    ($statement:literal, $end:literal) => {
        Sql {
            sqlite: concat!(
                "
        ",
                $statement,
                " AND user_id IN (SELECT value FROM jsonb_each($2))",
                $end
            ),
            postgres: concat!(
                "
        ",
                $statement,
                " AND user_id = ANY(ARRAY(SELECT jsonb_array_elements_text($2::jsonb)))",
                $end
            ),
        }
    };
}

/// One user for each delivery.
pub(super) const END_WAITING: Sql = of_users!(
    "DELETE FROM waiting WHERE message_id = $1 AND lease IS NULL",
    " RETURNING user_id"
);
pub(super) const FIND_WAITING: Sql = of_users!(
    "SELECT DISTINCT user_id FROM waiting WHERE message_id = $1",
    ""
);
pub(super) const FIND_ENDED: Sql = of_users!(
    "SELECT DISTINCT user_id FROM deliveries WHERE message_id = $1",
    ""
);

/// `$1`: the last batch of the page before, `$2`: the limit.
pub(super) const FIND_EVENT_BATCHES: Sql = Sql {
    sqlite: "SELECT lower(hex(id)), body FROM event_batches WHERE id > $1 ORDER BY id LIMIT $2",
    postgres: "SELECT encode(id, 'hex'), body FROM event_batches WHERE id > $1 ORDER BY id LIMIT $2",
};

/// `$1`: `[[app, user_id], ...]`. The answer has those that are erased.
pub(super) const FIND_ERASED: Sql = Sql {
    sqlite: "
        SELECT e.app, e.user_id FROM jsonb_each($1) r
        CROSS JOIN erasures e ON e.app = r.value->>0 AND e.user_id = r.value->>1",
    postgres: "
        SELECT e.app, e.user_id FROM jsonb_array_elements($1::jsonb) r(v)
        JOIN erasures e ON e.app = r.v->>0 AND e.user_id = r.v->>1",
};

/// `$1`: [`IN_PASS`], `$2`: the limit, `$3`: this node, which must still have the chore. Another node
/// may have begun a new pass otherwise.
const END_ERASURES: &str =
    "
        DELETE FROM erasures WHERE requested_at = $1
            AND (app, user_id) IN (SELECT app, user_id FROM erasures WHERE requested_at = $1 LIMIT $2)
            AND EXISTS (SELECT 1 FROM chores WHERE name = 'erase' AND lease = $3)
        RETURNING app, user_id";

#[cfg(test)]
pub(super) const PLANS: &[(super::sql::PlanKind, Sql)] = &[
    (super::sql::PlanKind::Batch, ERASE_DEVICES),
    (super::sql::PlanKind::Batch, ERASE_SUBSCRIPTIONS),
    (super::sql::PlanKind::Batch, ERASE_USERS),
    (super::sql::PlanKind::Batch, ERASE_USER_COUNTERS),
    (super::sql::PlanKind::Batch, ERASE_ACTIVITIES),
    (super::sql::PlanKind::Batch, ERASE_SOCKET_CONNECTIONS),
    (super::sql::PlanKind::Batch, ERASE_DELIVERIES),
    (super::sql::PlanKind::Batch, END_WAITING),
    (super::sql::PlanKind::Batch, FIND_WAITING),
    (super::sql::PlanKind::Batch, FIND_ENDED),
    (super::sql::PlanKind::Reader, FIND_PAGE_END),
    (super::sql::PlanKind::Reader, FIND_RECIPIENTS),
    (super::sql::PlanKind::Reader, FIND_DELIVERIES),
    (super::sql::PlanKind::Reader, FIND_EVENT_BATCHES),
    (super::sql::PlanKind::Reader, FIND_ERASED),
];

/// Users to take out of one open message.
struct Shrink {
    stopping: Stopping,
    id: MessageId,
    app: Box<str>,
    users: HashSet<Box<str>>,
}

impl Shrink {
    /// Returns whether no node has the message any more, nor a delivery to one of the users, along
    /// with any campaigns whose batch closed in this transaction.
    async fn store(
        &self,
        connection: &mut AnyConnection,
    ) -> sqlx::Result<(bool, BTreeSet<CampaignId>)> {
        let engine = self.stopping.engine;
        let open = sqlx::query(FIND_OPEN.text(engine))
            .bind(self.id.hex().as_str())
            .bind(&*self.app)
            .fetch_optional(&mut *connection)
            .await?;
        // One that ended meanwhile has only deliveries, which the step deletes next.
        let Some(open) = open else {
            return Ok((true, BTreeSet::new()));
        };
        let is_held = row::number::<i64>(&open, 0)? == 1;
        let is_due = row::number::<i64>(&open, 1)? == 1;
        if is_held {
            return Ok((false, BTreeSet::new()));
        }
        let Ok(mut recipients) = row::json::<Vec<Recipient>>(&open, 2) else {
            let gone = self.stopping.forget(connection, self.id).await?;
            return Ok((gone, BTreeSet::new()));
        };
        let campaign_id = read_campaign_id(open.try_get(3)?, 3)?;

        let users = to_json(&self.users);
        let stopped = find_users(connection, END_WAITING.text(engine), self.id, &users).await?;
        let held = find_users(connection, FIND_WAITING.text(engine), self.id, &users).await?;

        if let Some(cid) = campaign_id {
            let done = Positions::parse(open.try_get(4)?);
            let mut newly_done = Vec::new();
            let mut any_remaining = false;
            for (index, recipient) in recipients.iter_mut().enumerate() {
                if self.users.contains(&recipient.user) && !held.contains(&recipient.user) {
                    // Preserve positional indices for `done` and Phase 4 tracking.
                    *recipient = Recipient {
                        user: "".into(),
                        device: Some("".into()),
                    };
                    if is_due
                        && let Ok(pos) = u16::try_from(index)
                        && !done.contains(pos)
                    {
                        newly_done.push(pos);
                    }
                } else if is_due
                    && !recipient.user.is_empty()
                    && u16::try_from(index).is_ok_and(|pos| !done.contains(pos))
                {
                    any_remaining = true;
                }
            }
            let erased_count = (stopped.len() + newly_done.len()) as u64;
            let done_append = (!newly_done.is_empty()).then(|| compact_positions(newly_done));
            sqlx::query("UPDATE open_messages SET recipients = $2 WHERE id = $1")
                .bind(self.id.0.to_vec())
                .bind(to_json(&recipients))
                .execute(&mut *connection)
                .await?;
            if erased_count > 0 {
                let counts = BTreeMap::from([(
                    (cid, Status::Cancelled, Some(Reason::UserErased)),
                    erased_count,
                )]);
                upsert_campaign_counts(connection, engine, &counts).await?;
            }
            let change = Change {
                waiting: -(stopped.len() as i64),
                counts: Counts {
                    stopped: erased_count as u32,
                    ..Counts::default()
                },
                is_done: !any_remaining,
                is_held: false,
                unlisted: Some((Status::Cancelled, Reason::UserErased)),
                done_append,
            };
            let changes = BTreeMap::from([(self.id, change)]);
            let (_, closed_campaigns) = self
                .stopping
                .store_with_campaigns(connection, &changes, None, &Deliveries::new())
                .await?;
            return Ok((held.is_empty(), closed_campaigns));
        }

        let is_erased = |recipient: &Recipient| {
            self.users.contains(&recipient.user) && !held.contains(&recipient.user)
        };
        let mut unsent = 0;
        if is_due {
            // A node would still have sent to those of whom nothing has waited or ended.
            let ended = find_users(connection, FIND_ENDED.text(engine), self.id, &users).await?;
            let is_new = |user| !stopped.contains(user) && !ended.contains(user);
            let rest = recipients.iter();
            unsent = rest
                .filter(|one| is_erased(one) && is_new(&one.user))
                .count();
        }
        recipients.retain(|recipient| !is_erased(recipient));
        sqlx::query("UPDATE open_messages SET recipients = $2 WHERE id = $1")
            .bind(self.id.0.to_vec())
            .bind(to_json(&recipients))
            .execute(&mut *connection)
            .await?;
        // The deliveries would name the users, so the message only counts them.
        let change = Change {
            waiting: -(stopped.len() as i64),
            counts: Counts {
                stopped: (stopped.len() + unsent) as u32,
                ..Counts::default()
            },
            is_done: !is_due || recipients.is_empty(),
            is_held: false,
            unlisted: Some((Status::Cancelled, Reason::UserErased)),
            done_append: None,
        };
        let changes = BTreeMap::from([(self.id, change)]);
        self.stopping
            .store(connection, &changes, None, &Deliveries::new())
            .await?;
        Ok((held.is_empty(), BTreeSet::new()))
    }
}

/// Runs a statement of [`of_users`].
async fn find_users(
    connection: &mut AnyConnection,
    statement: &'static str,
    id: MessageId,
    users: &str,
) -> sqlx::Result<Vec<Box<str>>> {
    let query = sqlx::query(statement).bind(id.0.to_vec()).bind(users);
    let rows = query.fetch_all(connection).await?;
    rows.iter().map(|row| row::text(row, 0)).collect()
}

/// Where the text of a batch has its events.
const EVENTS: &str = "/data/events";

fn events_of(body: &Value) -> Option<&Vec<Value>> {
    body.pointer(EVENTS).and_then(Value::as_array)
}

/// The users that an event is about, or whose deliveries it lists.
fn named_users(event: &Value) -> impl Iterator<Item = (&str, &str)> {
    let data = &event["data"];
    let app = data["app"].as_str().unwrap_or_default();
    let problems = data["problems"].as_array().into_iter().flatten();
    let places = std::iter::once(data).chain(problems);
    places.filter_map(move |place| Some((app, place["user"].as_str()?)))
}

/// Takes users out of an event. Returns whether the event is still about something.
fn forget_users(event: &mut Value, is_erased: impl Fn(&str, &str) -> bool) -> bool {
    let app = event["data"]["app"].as_str().unwrap_or_default().to_owned();
    let is_named = |place: &Value| {
        let user = place["user"].as_str();
        user.is_some_and(|user| is_erased(&app, user))
    };
    if is_named(&event["data"]) {
        return false;
    }
    let problems = event.pointer_mut("/data/problems");
    if let Some(problems) = problems.and_then(Value::as_array_mut) {
        let count = problems.len();
        problems.retain(|problem| !is_named(problem));
        let removed = count - problems.len();
        let more = event["data"]["more_problems"].as_u64().unwrap_or_default();
        event["data"]["more_problems"] = (more + removed as u64).into();
    }
    true
}

impl Store {
    /// Deletes the devices and per-user records of a user, and asks for the pass that removes the user
    /// from messages, deliveries and events.
    pub async fn erase(&self, app: &AppName, user: &str) -> Result<(), StoreError> {
        let input = (app.clone(), Box::<str>::from(user), now());
        let engine = self.engine;
        let erase = self.change_devices(input, move |(app, user, now), connection| {
            Box::pin(async move {
                // In the order of `begin_erasures` and `end_erasures`, or both could wait for each
                // other.
                let plan = sqlx::query(PLAN).bind(*now);
                plan.execute(&mut *connection).await?;
                sqlx::query(REQUEST)
                    .bind(&**app)
                    .bind(&**user)
                    .bind(*now)
                    .execute(&mut *connection)
                    .await?;
                let target = to_json(&[(app, user)]);
                for statement in ERASE_USER_TABLES {
                    sqlx::query(statement.text(engine))
                        .bind(&target)
                        .execute(&mut *connection)
                        .await?;
                }
                Ok(())
            })
        });
        erase.await
    }

    /// Goes on with the pass of this chore, or begins one. `None` when no user waits for it. Then the
    /// chore is gone, and comes back with the next erasure.
    pub async fn begin_erasures(
        &self,
        guard: &ChoreGuard,
    ) -> Result<Option<ErasurePass>, StoreError> {
        let stored = guard.cursor.as_ref().and_then(|cursor| cursor.parse().ok());
        if stored.is_some() {
            return Ok(stored);
        }
        let input = (guard.chore, self.lease.node());
        let begin = self
            .writer
            .run(Queue::Other, input, |(chore, node), connection| {
                Box::pin(async move {
                    // Waits for an erasure that is being stored, which the next statement then sees.
                    let lock = sqlx::query(
                        "UPDATE chores SET cursor = NULL WHERE name = $1 AND lease = $2",
                    )
                    .bind(chore.name())
                    .bind(*node)
                    .execute(&mut *connection)
                    .await?;
                    if lock.rows_affected() == 0 {
                        return Ok(false);
                    }
                    let begin = sqlx::query(BEGIN).bind(IN_PASS);
                    let has_users = begin.execute(&mut *connection).await?.rows_affected() > 0;
                    if !has_users {
                        sqlx::query("DELETE FROM chores WHERE name = $1")
                            .bind(chore.name())
                            .execute(connection)
                            .await?;
                    }
                    Ok(has_users)
                })
            });
        let pass = ErasurePass {
            began_at: now(),
            place: Place::Messages(MessageId([0; 16])),
        };
        Ok(begin.await?.then_some(pass))
    }

    /// One step of the pass: a page of open messages with their deliveries, or one of event batches.
    pub async fn erase_step(&self, pass: ErasurePass) -> Result<ErasureStep, StoreError> {
        let mut users = 0;
        let next = match pass.place {
            Place::Messages(first) => {
                // The clocks of other nodes can be ahead.
                let end = MessageId::first_at(pass.began_at + millis(GRACE));
                let next = self.erase_from_messages(first, end).await?;
                let batches = Place::EventBatches(EventBatchId([0; 16]));
                Some(next.map_or(batches, Place::Messages))
            }
            Place::EventBatches(after) => {
                let next = self.erase_from_events(after).await?;
                Some(next.map_or(Place::End, Place::EventBatches))
            }
            Place::End => {
                users = self.end_erasures().await?;
                (users == USERS_PER_STEP as u64).then_some(Place::End)
            }
        };
        Ok(ErasureStep {
            users,
            next: next.map(|place| ErasurePass { place, ..pass }),
        })
    }

    /// Erases a page of messages before `end`. Returns where the next one begins. It is the same place
    /// while a node has a message to one of the users, because its results are not stored yet.
    async fn erase_from_messages(
        &self,
        first: MessageId,
        end: MessageId,
    ) -> Result<Option<MessageId>, StoreError> {
        let find_page_end = sqlx::query(self.text(FIND_PAGE_END))
            .bind(first.0.to_vec())
            .bind(end.0.to_vec())
            .bind(DELIVERIES_PER_STEP)
            .bind(MESSAGES_PER_STEP);
        let find_recipients = self.text(FIND_RECIPIENTS);
        // Reads first, because most pages have nothing to erase, and others can write meanwhile.
        let read = self.read(async |connection| {
            let row = find_page_end.fetch_one(&mut *connection).await?;
            let ends = [
                row::optional_message_id(&row, 0)?,
                row::optional_message_id(&row, 1)?,
            ];
            // A message with more deliveries than a page has is a page of its own.
            let next = ends.into_iter().flatten().min();
            let next = next.map(|next| next.max(first.nth(1)));
            let recipients = sqlx::query(find_recipients)
                .bind(first.0.to_vec())
                .bind(next.unwrap_or(end).0.to_vec())
                .fetch_all(connection)
                .await?;
            let messages = recipients.iter().map(|row| {
                let recipients: Option<Vec<Recipient>> = row::json(row, 2).ok();
                Ok((row::message_id(row, 0)?, row::text(row, 1)?, recipients))
            });
            Ok((next, messages.collect::<sqlx::Result<Vec<_>>>()?))
        });
        let (mut next, messages) = read.await?;
        let named = messages.iter().flat_map(|(_, app, recipients)| {
            let recipients = recipients.iter().flatten();
            recipients.map(move |recipient| (&**app, &*recipient.user))
        });
        let erased = self.find_erased(&named.collect()).await?;
        let mut finished_campaigns = BTreeSet::new();
        for (id, app, recipients) in &messages {
            let users = recipients.iter().flatten().filter(|recipient| {
                let one = (app.clone(), recipient.user.clone());
                erased.contains(&one)
            });
            let shrink = Shrink {
                stopping: self.stopping(),
                id: *id,
                app: app.clone(),
                users: users.map(|recipient| recipient.user.clone()).collect(),
            };
            // One whose recipients cannot be read may name any user.
            if shrink.users.is_empty() && recipients.is_some() {
                continue;
            }
            let store = self.writer.run(Queue::Other, shrink, |shrink, connection| {
                Box::pin(shrink.store(connection))
            });
            let (is_clear, closed) = store.await?;
            finished_campaigns.extend(closed);
            if !is_clear {
                next = Some(*id);
                break;
            }
        }
        if !finished_campaigns.is_empty() {
            let ids: Vec<_> = finished_campaigns.into_iter().collect();
            let _ = self.finish_campaigns_of(&ids).await;
        }
        self.erase_deliveries(first, next.unwrap_or(end)).await?;
        Ok(next)
    }

    async fn erase_deliveries(&self, first: MessageId, end: MessageId) -> Result<(), StoreError> {
        let page = (first.0.to_vec(), end.0.to_vec());
        let find = sqlx::query(self.text(FIND_DELIVERIES))
            .bind(&page.0)
            .bind(&page.1);
        let found = self.read(async |connection| find.fetch_optional(connection).await);
        if found.await?.is_none() {
            return Ok(());
        }
        let erase_text = self.text(ERASE_DELIVERIES);
        let erase = self
            .writer
            .run(Queue::Other, page, move |(first, end), connection| {
                Box::pin(async move {
                    let erase = sqlx::query(erase_text).bind(first).bind(end);
                    erase.execute(connection).await?;
                    Ok(())
                })
            });
        erase.await
    }

    /// Erases a page of event batches after this one. Returns the last one of the page, when there can
    /// be more.
    async fn erase_from_events(
        &self,
        after: EventBatchId,
    ) -> Result<Option<EventBatchId>, StoreError> {
        let find = sqlx::query(self.text(FIND_EVENT_BATCHES))
            .bind(after.0.to_vec())
            .bind(EVENT_BATCHES_PER_STEP);
        let page = self.read(async |connection| {
            let rows = find.fetch_all(connection).await?;
            let batches = rows.iter();
            let batches = batches.map(|row| Ok((row::message_id(row, 0)?.0, row::json(row, 1))));
            batches.collect::<sqlx::Result<Vec<([u8; 16], sqlx::Result<Value>)>>>()
        });
        let batches = page.await?;
        let is_last = batches.len() < EVENT_BATCHES_PER_STEP as usize;
        let last = batches.last().map(|(id, _)| EventBatchId(*id));

        let mut page = Vec::with_capacity(batches.len());
        for (id, body) in batches {
            match body {
                Ok(body) => page.push((id, body)),
                // It may name any user, and no receiver could read it.
                Err(error) => {
                    let batch_id = EventBatchId(id);
                    error!(%batch_id, %error, "deletes events that cannot be read");
                    self.replace_events(id, String::new(), 0).await?;
                }
            }
        }
        let events = page.iter().filter_map(|(_, body)| events_of(body));
        let named: HashSet<_> = events.flatten().flat_map(named_users).collect();
        if !named.is_empty() {
            let erased = self.find_erased(&named).await?;
            let is_erased = |app: &str, user: &str| erased.contains(&(app.into(), user.into()));
            for (id, mut body) in page {
                let events = events_of(&body).into_iter().flatten();
                let has_erased = events
                    .flat_map(named_users)
                    .any(|(app, user)| is_erased(app, user));
                if has_erased {
                    let events = body.pointer_mut(EVENTS).and_then(Value::as_array_mut);
                    let events = events.expect("these are the events above");
                    events.retain_mut(|event| forget_users(event, is_erased));
                    let count = events.len();
                    self.replace_events(id, body.to_string(), count).await?;
                }
            }
        }
        Ok(last.filter(|_| !is_last))
    }

    /// Which of these users of apps are erased.
    async fn find_erased(
        &self,
        users: &HashSet<(&str, &str)>,
    ) -> Result<HashSet<(Box<str>, Box<str>)>, StoreError> {
        if users.is_empty() {
            return Ok(HashSet::new());
        }
        let find = sqlx::query(self.text(FIND_ERASED)).bind(to_json(users));
        self.read(async |connection| {
            let rows = find.fetch_all(connection).await?;
            let users = rows.iter();
            users
                .map(|row| Ok((row::text(row, 0)?, row::text(row, 1)?)))
                .collect()
        })
        .await
    }

    /// Changes the text of a batch, or deletes it when it has no event any more.
    async fn replace_events(
        &self,
        id: [u8; 16],
        body: String,
        count: usize,
    ) -> Result<(), StoreError> {
        let input = (id.to_vec(), body, count as i64);
        let replace = self
            .writer
            .run(Queue::Other, input, |(id, body, count), connection| {
                Box::pin(async move {
                    let query = if *count == 0 {
                        sqlx::query("DELETE FROM event_batches WHERE id = $1").bind(id)
                    } else {
                        sqlx::query(
                            "UPDATE event_batches SET body = $2, event_count = $3 WHERE id = $1",
                        )
                        .bind(id)
                        .bind(body)
                        .bind(*count)
                    };
                    query.execute(connection).await?;
                    Ok(())
                })
            });
        replace.await
    }

    /// Deletes requests that the pass has served, with the devices of their users, and stores their
    /// events. Returns their number.
    async fn end_erasures(&self) -> Result<u64, StoreError> {
        let input = (self.lease.node(), self.events.clone(), now());
        let engine = self.engine;
        let end = self.writer.run(
            Queue::Other,
            input,
            move |(node, events, now), connection| {
                Box::pin(async move {
                    let rows = sqlx::query(END_ERASURES)
                        .bind(IN_PASS)
                        .bind(USERS_PER_STEP)
                        .bind(*node)
                        .fetch_all(&mut *connection)
                        .await?;
                    let mut users: Vec<(&str, &str)> = Vec::with_capacity(rows.len());
                    for row in &rows {
                        users.push((row.try_get(0)?, row.try_get(1)?));
                    }
                    // Those that were registered since the request, or nothing would ever delete them.
                    let targets = to_json(&users);
                    for statement in ERASE_USER_TABLES {
                        sqlx::query(statement.text(engine))
                            .bind(&targets)
                            .execute(&mut *connection)
                            .await?;
                    }
                    let erased = users.iter();
                    let erased =
                        erased.filter_map(|(app, user)| events.user_erased(app, user, *now));
                    let erased = batches(erased.collect(), *now);
                    insert_events(connection, engine, &erased, None, *now).await?;
                    Ok(rows.len() as u64)
                })
            },
        );
        end.await
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_pass_comes_back_from_its_text() {
        for (place, text) in [
            (Place::Messages(MessageId([0; 16])), "msg_0"),
            (Place::EventBatches(EventBatchId([1; 16])), "evt_0101"),
            (Place::End, "end"),
        ] {
            let pass = ErasurePass {
                began_at: 1_798_538_400_012,
                place,
            };
            let stored = pass.to_string();
            assert!(stored.starts_with(&format!("1798538400012 {text}")));
            assert_eq!(stored.parse(), Ok(pass));
        }
        for wrong in ["", "end", "x end", "1 msg_0", "1 end more"] {
            assert_eq!(wrong.parse::<ErasurePass>(), Err(InvalidPass), "{wrong}");
        }
    }

    #[test]
    fn an_event_forgets_users_but_keeps_their_number() {
        let is_erased = |app: &str, user: &str| app == "shop" && user == "ann";
        let ended = |app: &str, users: &[&str]| {
            let problems = users.iter().map(|user| json!({ "user": user }));
            let problems: Vec<_> = problems.collect();
            json!({ "data": { "app": app, "problems": problems, "more_problems": 2 } })
        };
        let mut event = ended("shop", &["ann", "bob", "ann"]);
        assert_eq!(named_users(&event).count(), 3);
        assert!(forget_users(&mut event, is_erased));
        let mut expected = ended("shop", &["bob"]);
        expected["data"]["more_problems"] = json!(4);
        assert_eq!(event, expected);

        let mut other = ended("blog", &["ann"]);
        assert!(forget_users(&mut other, is_erased));
        assert_eq!(other, ended("blog", &["ann"]));
        let mut about = json!({ "data": { "app": "shop", "user": "ann" } });
        assert_eq!(named_users(&about).next(), Some(("shop", "ann")));
        assert!(!forget_users(&mut about, is_erased));
        let mut alert = json!({ "data": { "app": "shop", "count": 1 } });
        assert!(forget_users(&mut alert, is_erased));
    }
}
