//! Messages and waits that this node took, but cannot read or not even end. A node of another version may
//! have stored them, or knows better what to do, so they wait for one that can, until they expire.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use sqlx::{AnyConnection, Row, any::AnyRow};
use tracing::{error, warn};

use super::{
    Queue, Store, StoreError,
    engine::Engine,
    finish::{Change, Deliveries},
    load::read_ids,
    row,
    rows::{DeliveryId, Rows},
    sql,
    stop::{Stopping, end_of_wait, not_begun},
    take::{Held, OfMessage},
    unclaimed::Claim,
};
use crate::{
    decision::PAUSE_OF_UNREADABLE,
    message::{Counts, MAX_LIFE, Message, Recipient},
    model::{AppName, Lane, MessageId, Millis, NodeId, Status, millis, now},
    reason::Reason,
    story::{Entry, Story},
};

const REASON: Reason = Reason::StoredDataUnreadable;

/// A message, or one of its deliveries that waited, that this node can read, but where each try to send or
/// to end it brings a mistake to light.
#[derive(Clone)]
pub struct Stuck {
    pub message: Arc<Message>,
    /// The user and the device of the delivery.
    pub wait: Option<(Box<str>, Box<str>)>,
    /// Whether its story has the reason already.
    pub is_told: bool,
}

/// What expired before a node could read or end it.
#[derive(Clone)]
pub struct Expired {
    id: MessageId,
    app: AppName,
    part: Part,
}

#[derive(Clone)]
enum Part {
    /// The message, with its recipients if they can be read.
    Message(Option<Vec<Recipient>>),
    /// A user and a device that waited.
    Wait(Box<str>, Box<str>),
}

/// The rows of a take that cannot be read.
pub struct Unreadable {
    at: Millis,
    later: Later,
    expired: Vec<Expired>,
    /// All waits of a message have the same problem.
    told: BTreeSet<MessageId>,
}

impl Unreadable {
    pub fn new() -> Self {
        Self {
            at: now(),
            later: Later::new(REASON),
            expired: Vec::new(),
            told: BTreeSet::new(),
        }
    }

    /// Adds a row of [`sql::TAKE_URGENT_MESSAGES`].
    pub fn add_message(&mut self, row: &AnyRow, id: MessageId, error: &sqlx::Error) {
        let expires_at = row.try_get(5).ok();
        match self.next_try(id, expires_at, row.try_get(9).ok().flatten(), error) {
            Some((due_at, entry)) => self.later.messages.push(&(id.hex(), due_at, entry)),
            None => self.expired.push(Expired {
                id,
                app: row.try_get::<&str, _>(1).unwrap_or_default().into(),
                part: Part::Message(row::json(row, 2).ok()),
            }),
        }
    }

    /// Adds a row of [`sql::TAKE_URGENT_WAITING`].
    pub fn add_wait(&mut self, row: &AnyRow, (id, user, device): DeliveryId, error: &sqlx::Error) {
        let message: Option<OfMessage> = row::json(row, 5).ok();
        let expires_at = message.as_ref().map(|message| message.expires_at);
        match self.next_try(id, expires_at, row.try_get(4).ok(), error) {
            Some((due_at, entry)) => {
                let wait = (id.hex(), user, device, due_at, entry);
                self.later.waits.push(&wait);
            }
            None => self.expired.push(Expired {
                id,
                app: message.as_ref().map_or("", |message| &message.app).into(),
                part: Part::Wait(user, device),
            }),
        }
    }

    /// When the row is due again, with the entry that its story does not have yet. `None` when it has
    /// expired.
    fn next_try(
        &mut self,
        id: MessageId,
        expires_at: Option<Millis>,
        story: Option<&str>,
        error: &sqlx::Error,
    ) -> Option<(Millis, Option<String>)> {
        let is_known = story.is_some_and(|story| story.contains(REASON.code()));
        if !is_known && self.told.insert(id) {
            error!(message_id = %id, %error, "cannot read a message that a node stored");
        }
        // The time of the message itself can be damaged.
        let last = id.created_at() + millis(MAX_LIFE);
        let expires_at = expires_at.map_or(last, |at| at.min(last));
        let entry = (!is_known).then(|| Entry::waiting(self.at, REASON, None).compact());
        (expires_at > self.at).then(|| (expires_at.min(self.at + PAUSE_OF_UNREADABLE), entry))
    }

    /// Puts the rows off that have not expired, and returns the others, which keep the lease.
    pub async fn put_off(
        self,
        connection: &mut AnyConnection,
        engine: Engine,
        node: NodeId,
    ) -> sqlx::Result<Vec<Expired>> {
        self.later.store(connection, engine, node).await?;
        Ok(self.expired)
    }
}

/// Rows whose next try is later.
struct Later {
    /// `[id, due_at, an entry of the story or null]`
    messages: Rows,
    /// `[message_id, user_id, device_id, due_at, an entry of the story or null]`
    waits: Rows,
    reason: Reason,
}

impl Later {
    fn new(reason: Reason) -> Self {
        Self {
            messages: Rows::default(),
            waits: Rows::default(),
            reason,
        }
    }

    async fn store(
        &self,
        connection: &mut AnyConnection,
        engine: Engine,
        node: NodeId,
    ) -> sqlx::Result<()> {
        if !self.messages.is_empty() {
            let query = sqlx::query(sql::PUT_OFF.text(engine)).bind(self.messages.text());
            query.bind(node).execute(&mut *connection).await?;
        }
        if !self.waits.is_empty() {
            let query = sqlx::query(sql::PUT_OFF_WAITS.text(engine)).bind(self.waits.text());
            let query = query.bind(node).bind(self.reason.code());
            query.execute(connection).await?;
        }
        Ok(())
    }
}

impl Held {
    pub(super) fn add(&mut self, expired: &[Expired]) {
        for Expired { id, part, .. } in expired {
            match part {
                Part::Message(_) => self.messages.push(*id),
                Part::Wait(user, device) => {
                    self.waits.push((*id, user.clone(), device.clone()));
                }
            }
        }
    }
}

impl Store {
    /// Ends what expired in a take, and settles its claim. This has a transaction of its own, so that a
    /// row that cannot end does not stop the take. After a failure, the next take finds the rows again.
    pub(super) async fn finish_take(
        &self,
        node: NodeId,
        lane: Lane,
        expired: Vec<Expired>,
        mut claim: Claim,
    ) {
        if !expired.is_empty()
            && let Err(error) = self.end_expired(node, lane, &expired, REASON).await
        {
            warn!(%error, "cannot end messages that expired");
            claim.rows = Held::default();
            claim.rows.add(&expired);
            return;
        }
        claim.settle();
    }

    /// Puts off what is stuck, or ends it when it has expired. Without that, it would come back at once
    /// and for ever. Tries again until that is stored or the lease is lost.
    pub async fn put_off(&self, node: NodeId, stuck: Stuck) -> Result<(), StoreError> {
        const REASON: Reason = Reason::InternalError;
        let Stuck {
            message,
            wait,
            is_told,
        } = stuck;
        let at = now();
        if message.expires_at <= at {
            let part = wait.map_or_else(
                || Part::Message(Some(message.recipients.clone())),
                |(user, device)| Part::Wait(user, device),
            );
            let expired = [Expired {
                id: message.id,
                app: message.app.clone(),
                part,
            }];
            let end = |_| self.end_expired(node, message.lane, &expired, REASON);
            self.insist(node, end).await?;
            return Ok(());
        }
        let due_at = message.expires_at.min(at + PAUSE_OF_UNREADABLE);
        let id = message.id.hex();
        let entry = (!is_told).then(|| Entry::waiting(at, REASON, None).compact());
        let mut later = Later::new(REASON);
        match wait {
            Some((user, device)) => later.waits.push(&(id, user, device, due_at, entry)),
            None => later.messages.push(&(id, due_at, entry)),
        }
        let later = Arc::new(later);
        let write = |_| {
            let input = (Arc::clone(&later), self.engine, node);
            let queue = Queue::of_take(message.lane);
            self.writer
                .run(queue, input, |(later, engine, node), connection| {
                    Box::pin(later.store(connection, *engine, *node))
                })
        };
        self.insist(node, write).await?;
        Ok(())
    }

    async fn end_expired(
        &self,
        node: NodeId,
        lane: Lane,
        expired: &[Expired],
        reason: Reason,
    ) -> Result<(), StoreError> {
        let write = |expired| {
            let input: (_, Arc<[Expired]>) = (self.stopping(), expired);
            self.writer.run(
                Queue::of_take(lane),
                input,
                move |(stopping, expired), connection| {
                    Box::pin(stopping.expire(connection, node, expired, reason))
                },
            )
        };
        let skip = |Expired { id, app, .. }: &Expired, error: &StoreError| {
            error!(message_id = %id, %error, "a message cannot end, so this node keeps it");
            (app.clone(), 0)
        };
        let ended = self.write_in_parts(expired.to_vec(), write, skip).await?;
        for (app, count) in ended.into_iter().filter(|(_, count)| *count > 0) {
            self.count_ended(&app, Status::Failed, reason, count);
        }
        Ok(())
    }
}

impl Stopping {
    /// Ends a message that no node holds and whose recipients cannot be read, because it may name a user
    /// who is erased. Returns whether it is gone. A node can still hold some of its waits, and each other
    /// one ends at once.
    pub async fn forget(
        &self,
        connection: &mut AnyConnection,
        id: MessageId,
    ) -> sqlx::Result<bool> {
        let digits = id.hex();
        let find = sqlx::query(sql::FIND_WAITS.text(self.engine)).bind(digits.as_str());
        let waits = find.fetch_all(&mut *connection).await?;
        let waits = waits.iter();
        let waits = waits.map(|wait| Ok((id, row::text(wait, 0)?, row::text(wait, 1)?)));
        let waits = waits.collect::<sqlx::Result<Vec<_>>>()?;
        let end = (Status::Failed, REASON, now());
        let mut ended = Deliveries::new();
        self.end_waits(connection, &waits, None, end, &mut ended)
            .await?;
        let ended = ended.remove(&id).unwrap_or_default();
        let is_last = ended.len() == waits.len();
        let change = Change {
            waiting: -(ended.len() as i64),
            counts: Counts::of(&ended),
            is_done: is_last,
            is_held: false,
            unlisted: Some((Status::Failed, REASON)),
            done_append: None,
        };
        // The deliveries would name users, so the message only counts them.
        let changes = BTreeMap::from([(id, change)]);
        self.store(connection, &changes, None, &Deliveries::new())
            .await?;
        if is_last {
            warn!(message_id = %id, "ended a message that cannot be read, for the erasure of a user");
        }
        Ok(is_last)
    }

    /// Ends those of the rows that `node` still holds, and returns how many deliveries of each app
    /// ended with them.
    async fn expire(
        &self,
        connection: &mut AnyConnection,
        node: NodeId,
        expired: &[Expired],
        reason: Reason,
    ) -> sqlx::Result<Vec<(AppName, u64)>> {
        let ids = BTreeSet::from_iter(expired.iter().map(|it| it.id));
        let ids = Rows::of(ids.into_iter().map(MessageId::hex));
        let lock = sqlx::query(sql::LOCK.text(self.engine)).bind(ids.text());
        let mut held = BTreeSet::new();
        for message in &lock.bind(node).fetch_all(&mut *connection).await? {
            if row::number::<i64>(message, 1)? == 1 {
                held.insert(row::message_id(message, 0)?);
            }
        }
        let waits = expired.iter().filter_map(|it| match &it.part {
            Part::Wait(user, device) => Some((it.id, user.clone(), device.clone())),
            Part::Message(_) => None,
        });
        let messages = expired.iter().filter_map(|it| match &it.part {
            Part::Message(recipients) if held.contains(&it.id) => Some((it.id, recipients)),
            _ => None,
        });

        let end = (Status::Failed, reason, now());
        let mut ended = Deliveries::new();
        let waits: Vec<_> = waits.collect();
        self.end_waits(connection, &waits, Some(node), end, &mut ended)
            .await?;
        let mut changes = BTreeMap::new();
        for (id, deliveries) in &ended {
            let change = Change {
                waiting: -(deliveries.len() as i64),
                ..Change::default()
            };
            changes.insert(*id, change);
        }

        let messages: Vec<_> = messages.collect();
        let ids = Rows::of(messages.iter().map(|(id, _)| id.hex()));
        let before = if messages.is_empty() {
            Vec::new()
        } else {
            let query = sqlx::query(sql::HANDLED_BEFORE.text(self.engine)).bind(ids.text());
            read_ids(&query.fetch_one(&mut *connection).await?)?
        };
        for (id, recipients) in messages {
            let change = changes.entry(id).or_default();
            (change.is_held, change.is_done) = (true, true);
            let Some(recipients) = recipients else {
                change.unlisted = Some((Status::Failed, reason));
                continue;
            };
            let begun = before.iter().filter(|(other, ..)| *other == id);
            let begun = begun.map(|(_, user, device)| (&**user, &**device));
            let rest = not_begun(recipients, begun).map(|Recipient { user, device }| {
                let device = device.clone().unwrap_or_default();
                end_of_wait(user.clone(), device, None, 0, Story::default(), end)
            });
            ended.entry(id).or_default().to_mut().extend(rest);
        }
        for (id, deliveries) in &ended {
            changes.entry(*id).or_default().counts = Counts::of(deliveries);
        }
        self.store(connection, &changes, Some(node), &ended).await?;

        let apps: BTreeMap<_, _> = expired.iter().map(|it| (it.id, &it.app)).collect();
        let ended = ended.iter();
        let ended = ended.map(|(id, deliveries)| (apps[id].clone(), deliveries.len() as u64));
        Ok(ended.collect())
    }
}
