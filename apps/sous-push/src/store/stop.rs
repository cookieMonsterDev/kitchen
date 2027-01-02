//! Ends deliveries that no node holds, because of a request or of a newer message.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    sync::Arc,
};

use sqlx::{AnyConnection, Row};
use tracing::error;

use super::{
    Queue, Store, StoreError,
    campaigns::upsert_campaign_counts,
    engine::Engine,
    events::insert_events,
    finish::{self, Change, Completed, Counted, Deliveries, push_result, read_campaign_id},
    load::read_ids,
    row,
    rows::{DeliveryId, MAX_ROWS, Rows},
    sql,
};
use crate::{
    message::{Counts, Ended, Message, Recipient},
    model::{AppName, CampaignId, Hex, MessageId, Millis, NodeId, ProviderKind, Status, now},
    reason::Reason,
    story::Story,
    webhooks::{EventBuilder, batches},
};

/// Deliveries that a newer message with the same key replaces.
pub type Obsolete = HashSet<DeliveryId>;

/// What the request to cancel a message did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cancelled {
    NotFound,
    Finished,
    /// A node holds all that is left of it, so it is too late.
    Sending,
    /// The counts are of recipients and devices. A cancelled message without a lease ends with a
    /// delivery for each recipient, with an empty device for a whole user.
    Done {
        status: Status,
        cancelled: u32,
        /// Those that ended before, and those that a node holds.
        not_cancelled: u32,
    },
}

impl Store {
    /// Ends deliveries of older messages with the same replace key that still wait, as
    /// `replaced_by_newer`. Returns those of these messages for which there is a newer one. One statement
    /// for all messages that have a key.
    pub async fn replace_older(&self, messages: &[Arc<Message>]) -> Result<Obsolete, StoreError> {
        let mut asked = Vec::new();
        for message in messages {
            let Some(replace_id) = message.replace_id else {
                continue;
            };
            let (replace_id, id) = (Hex::of(&replace_id.0), message.id.hex());
            for Recipient { user, device } in &message.recipients {
                asked.push((replace_id, user, device, id, &message.app));
            }
        }
        let mut obsolete = Obsolete::new();
        if asked.is_empty() {
            return Ok(obsolete);
        }
        let lane = messages[0].lane;
        let mut found = Vec::new();
        let mut parts = vec![&asked[..]];
        while let Some(part) = parts.pop() {
            let rows = Rows::of(part);
            let query = sqlx::query(self.text(sql::REPLACED)).bind(rows.text());
            let read = self.read_batch(lane, "replaced messages", part.len(), async |connection| {
                query.fetch_all(connection).await
            });
            match read.await {
                Ok(rows) => found.extend(rows),
                Err(StoreError::TooSlow) => parts.extend(part.chunks(part.len().div_ceil(2))),
                Err(error) => return Err(error),
            }
        }
        let mut waits: BTreeMap<Box<str>, BTreeSet<DeliveryId>> = BTreeMap::new();
        for row in &found {
            let name = (
                row::message_id(row, 0)?,
                row::text(row, 1)?,
                row::text(row, 2)?,
            );
            match row::optional_text(row, 3)? {
                Some(app) => waits.entry(app).or_default().insert(name),
                None => obsolete.insert(name),
            };
        }

        let replace = |waits| {
            let input: (_, Arc<[DeliveryId]>) = (self.stopping(), waits);
            self.writer.run(
                Queue::of_take(lane),
                input,
                |(stopping, waits), connection| {
                    Box::pin(async { Ok(vec![stopping.replace(connection, waits).await?]) })
                },
            )
        };
        let skip = |(message_id, ..): &DeliveryId, error: &StoreError| {
            error!(%message_id, %error, "an older message cannot be replaced, so it still waits");
            (0_u64, BTreeSet::new())
        };
        let mut finished_campaigns = BTreeSet::new();
        for (app, waits) in waits {
            let waits: Vec<_> = waits.into_iter().collect();
            for waits in waits.chunks(MAX_ROWS) {
                let outcomes = self.write_in_parts(waits.to_vec(), replace, skip).await?;
                let mut count = 0;
                for (replaced, campaigns) in outcomes {
                    count += replaced;
                    finished_campaigns.extend(campaigns);
                }
                self.count_ended(&app, Status::Replaced, Reason::ReplacedByNewer, count);
            }
        }
        if !finished_campaigns.is_empty() {
            let ids: Vec<_> = finished_campaigns.into_iter().collect();
            let _ = self.finish_campaigns_of(&ids).await;
        }
        Ok(obsolete)
    }

    /// Ends what no node holds.
    pub async fn cancel(&self, app: &AppName, id: MessageId) -> Result<Cancelled, StoreError> {
        let input = (self.stopping(), app.clone(), id);
        let write = self
            .writer
            .run(Queue::Other, input, |(stopping, app, id), connection| {
                Box::pin(stopping.cancel(connection, app, *id))
            });
        let result = write.await?;
        if let Cancelled::Done { cancelled, .. } = result {
            let reason = Reason::CancelledByRequest;
            self.count_ended(app, Status::Cancelled, reason, cancelled.into());
        }
        Ok(result)
    }

    pub(super) fn stopping(&self) -> Stopping {
        Stopping {
            engine: self.engine,
            builder: self.events.clone(),
        }
    }

    pub(super) fn count_ended(&self, app: &str, status: Status, reason: Reason, count: u64) {
        self.metrics
            .deliveries_finished(app, None, status, Some(reason), count);
    }
}

/// What the transactions need of the store.
pub struct Stopping {
    pub engine: Engine,
    pub builder: EventBuilder,
}

impl Stopping {
    /// Ends those of these waits that no node has taken since they were found, and returns their
    /// number along with any campaigns whose batch closed.
    async fn replace(
        &self,
        connection: &mut AnyConnection,
        waits: &[DeliveryId],
    ) -> sqlx::Result<(u64, BTreeSet<CampaignId>)> {
        // Messages come before the rows of `waiting`, as in `record`.
        let ids: BTreeSet<_> = waits.iter().map(|(id, ..)| *id).collect();
        let ids = Rows::of(ids.into_iter().map(MessageId::hex));
        let lock = sqlx::query(sql::LOCK.text(self.engine))
            .bind(ids.text())
            .bind(None::<NodeId>);
        lock.fetch_all(&mut *connection).await?;

        let end = (Status::Replaced, Reason::ReplacedByNewer, now());
        let mut ended = Deliveries::new();
        self.end_waits(connection, waits, None, end, &mut ended)
            .await?;
        let mut changes = BTreeMap::new();
        for (id, deliveries) in &ended {
            changes.insert(*id, stopped(deliveries, deliveries.len()));
        }
        let (_, campaigns) = self
            .store_with_campaigns(connection, &changes, None, &ended)
            .await?;
        let count = ended
            .values()
            .map(|deliveries| deliveries.len() as u64)
            .sum();
        Ok((count, campaigns))
    }

    async fn cancel(
        &self,
        connection: &mut AnyConnection,
        app: &AppName,
        id: MessageId,
    ) -> sqlx::Result<Cancelled> {
        let digits = id.hex();
        let find = |sql: sql::Sql| sqlx::query(sql.text(self.engine)).bind(digits.as_str());
        let open = find(sql::FIND_OPEN).bind(&**app);
        let Some(open) = open.fetch_optional(&mut *connection).await? else {
            let finished = find(sql::FIND_FINISHED).bind(&**app);
            let finished = finished.fetch_optional(connection).await?;
            return Ok(finished.map_or(Cancelled::NotFound, |_| Cancelled::Finished));
        };
        // Internal campaign batches are cancelled via `cancel_campaign`, never as a message.
        if read_campaign_id(open.try_get(3)?, 3)?.is_some() {
            return Ok(Cancelled::NotFound);
        }
        let is_held = row::number::<i64>(&open, 0)? == 1;
        let is_due = row::number::<i64>(&open, 1)? == 1;
        let recipients: Vec<Recipient> = row::json(&open, 2)?;

        let mut waits = Vec::new();
        let mut held = 0;
        for wait in &find(sql::FIND_WAITS).fetch_all(&mut *connection).await? {
            if row::number::<i64>(wait, 2)? == 1 {
                held += 1;
            } else {
                waits.push((id, row::text(wait, 0)?, row::text(wait, 1)?));
            }
        }
        let ids = Rows::of([digits]);
        let before = sqlx::query(sql::HANDLED_BEFORE.text(self.engine)).bind(ids.text());
        let before = read_ids(&before.fetch_one(&mut *connection).await?)?;
        let ended_before = before.len().saturating_sub(waits.len() + held);
        let begun = before.iter().map(|(_, user, device)| (&**user, &**device));
        let rest = not_begun(&recipients, begun);

        let at = now();
        let end = (Status::Cancelled, Reason::CancelledByRequest, at);
        let mut ended = Deliveries::new();
        if is_held {
            held += rest.count();
        } else if is_due {
            let rest = rest.map(|Recipient { user, device }| {
                let device = device.clone().unwrap_or_default();
                end_of_wait(user.clone(), device, None, 0, Story::default(), end)
            });
            ended.insert(id, rest.collect());
        }
        self.end_waits(connection, &waits, None, end, &mut ended)
            .await?;
        let deliveries = ended.entry(id).or_default();
        let cancelled = deliveries.len() as u32;
        if cancelled == 0 && (is_held || held > 0) {
            return Ok(Cancelled::Sending);
        }
        let change = Change {
            is_done: !is_held,
            ..stopped(deliveries, waits.len())
        };
        let status = self
            .store(connection, &BTreeMap::from([(id, change)]), None, &ended)
            .await?;
        Ok(Cancelled::Done {
            status: status.unwrap_or(Status::Sending),
            cancelled,
            not_cancelled: (ended_before + held) as u32,
        })
    }

    /// Deletes rows of `waiting` that `node` holds, or that no node holds, and adds the ends of their
    /// deliveries.
    pub async fn end_waits(
        &self,
        connection: &mut AnyConnection,
        waits: &[DeliveryId],
        node: Option<NodeId>,
        end: (Status, Reason, Millis),
        ended: &mut Deliveries<'_>,
    ) -> sqlx::Result<()> {
        if waits.is_empty() {
            return Ok(());
        }
        let waits = Rows::of_waits(waits);
        let query = sqlx::query(sql::END_WAITS.text(self.engine))
            .bind(waits.text())
            .bind(node);
        for wait in &query.fetch_all(connection).await? {
            let id = row::message_id(wait, 0)?;
            let wait_reason = row::optional_text(wait, 6)?;
            let effective_end = if end.0 == Status::Replaced
                && wait_reason.as_deref() == Some(Reason::Grouping.code())
            {
                (end.0, Reason::Combined, end.2)
            } else {
                end
            };
            let delivery = end_of_wait(
                row::text(wait, 1)?,
                row::text(wait, 2)?,
                row::optional_number(wait, 3).unwrap_or_default(),
                row::number(wait, 4).unwrap_or_default(),
                row::story(wait, 5, id),
                effective_end,
            );
            let deliveries = ended.entry(id).or_default();
            deliveries.to_mut().push(delivery);
        }
        Ok(())
    }

    /// Returns the status of a message that is complete now, if there is one. `node` is the one whose
    /// lease the messages must have, if any.
    pub async fn store(
        &self,
        connection: &mut AnyConnection,
        changes: &BTreeMap<MessageId, Change>,
        node: Option<NodeId>,
        ended: &Deliveries<'_>,
    ) -> sqlx::Result<Option<Status>> {
        let (status, _) = self
            .store_with_campaigns(connection, changes, node, ended)
            .await?;
        Ok(status)
    }

    /// Like [`Self::store`], also returning campaigns whose batch closed so the caller can run
    /// post-commit completion detection.
    pub async fn store_with_campaigns(
        &self,
        connection: &mut AnyConnection,
        changes: &BTreeMap<MessageId, Change>,
        node: Option<NodeId>,
        ended: &Deliveries<'_>,
    ) -> sqlx::Result<(Option<Status>, BTreeSet<CampaignId>)> {
        let engine = self.engine;
        let Counted {
            complete,
            campaigns,
        } = finish::count(connection, engine, changes, node).await?;
        let mut results = Rows::default();
        let mut campaign_counts: BTreeMap<(CampaignId, Status, Option<Reason>), u64> =
            BTreeMap::new();
        for (id, deliveries) in ended {
            if let Some(&cid) = campaigns.get(id) {
                for delivery in &**deliveries {
                    *campaign_counts
                        .entry((cid, delivery.status, delivery.reason))
                        .or_default() += 1;
                }
            } else {
                for delivery in &**deliveries {
                    push_result(&mut results, *id, delivery, None);
                }
            }
        }
        finish::insert(connection, sql::RESULTS.text(engine), &results).await?;
        upsert_campaign_counts(connection, engine, &campaign_counts).await?;
        let at = now();
        let Completed {
            history,
            events,
            status,
            campaigns: closed_campaigns,
        } = finish::complete(connection, engine, &self.builder, complete, ended, at).await?;
        finish::insert(connection, sql::HISTORY.text(engine), &history).await?;
        insert_events(connection, engine, &batches(events, at), None, at).await?;
        Ok((status, closed_campaigns))
    }
}

/// The change of a message of which only these deliveries end, so many of them after a wait.
pub(super) fn stopped(deliveries: &[Ended], waited: usize) -> Change {
    Change {
        waiting: -(waited as i64),
        counts: Counts::of(deliveries),
        ..Change::default()
    }
}

/// The recipients with which no node has begun, as `begun` has users and devices. Nobody knows which
/// devices of a user are left when a node had begun with them.
pub fn not_begun<'a>(
    recipients: &'a [Recipient],
    begun: impl Iterator<Item = (&'a str, &'a str)>,
) -> impl Iterator<Item = &'a Recipient> {
    let devices: BTreeSet<_> = begun.collect();
    let users: BTreeSet<_> = devices.iter().map(|(user, _)| *user).collect();
    recipients
        .iter()
        .filter(move |Recipient { user, device }| match device {
            Some(device) => !devices.contains(&(&**user, &**device)),
            None => !users.contains(&**user),
        })
}

pub fn end_of_wait(
    user: Box<str>,
    device: Box<str>,
    provider: Option<ProviderKind>,
    tries: u32,
    story: Story,
    (status, reason, finished_at): (Status, Reason, Millis),
) -> Ended {
    Ended {
        user,
        device,
        provider,
        status,
        reason: Some(reason),
        tries,
        finished_at,
        took: None,
        provider_id: None,
        story,
    }
}
