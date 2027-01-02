//! Takes messages from the tables when they are due and there is room for them.

use std::{sync::Arc, time::Duration};

use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use super::{
    Dispatcher, Records,
    budget::{Portion, Size},
    clock::Time,
    intake::{Item, Wait},
};
use crate::{
    message::Message,
    model::{Lane, Millis},
    store::StoreError,
};

const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// How soon to look again when more is due than there is room for.
const ROOM_INTERVAL: Duration = Duration::from_millis(50);

/// The rows of one statement.
const MAX_URGENT: usize = 500;
const MAX_OTHERS: usize = 200;
/// Each campaign batch carries up to 1,000 recipients, so take a bounded number at once.
const MAX_CAMPAIGN_BATCHES: usize = 8;

/// The memory that a row is expected to need, before any was taken.
const TYPICAL_BYTES: usize = 4 * 1024;

/// The memory that the last rows of a lane needed, for each table. A message can have many recipients,
/// and a wait has only one.
#[derive(Clone, Copy)]
struct Typical {
    message: usize,
    wait: usize,
}

/// What is left to take after a turn.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Rest {
    Nothing,
    WithoutRoom,
    More,
}

impl<R: Records> Dispatcher<R> {
    pub(super) async fn take_due(&self, stop: CancellationToken) {
        let mut typical = [Typical {
            message: TYPICAL_BYTES,
            wait: TYPICAL_BYTES,
        }; 3];
        while !stop.is_cancelled() {
            // It goes on after a stop, so that no message is taken without somebody who has it.
            let rest = self.take_turn(&mut typical).await;
            let rest = rest.unwrap_or_else(|error| {
                self.database_outages.record_failure(&error);
                Rest::Nothing
            });
            let wait = match rest {
                Rest::Nothing => POLL_INTERVAL,
                Rest::WithoutRoom => ROOM_INTERVAL,
                Rest::More => continue,
            };
            tokio::select! {
                () = stop.cancelled() => {}
                () = self.due.notified() => {}
                () = sleep(wait) => {}
            }
        }
    }

    /// Takes what is due once from each table, urgent messages first, then direct, then campaigns.
    /// When one table fails, it goes on with the others.
    async fn take_turn(&self, typical: &mut [Typical; 3]) -> Result<Rest, StoreError> {
        let next = self.records.next_due().await?;
        self.database_outages.record_success();
        let now = Time::now().millis;
        let is_due = |at: Option<Millis>| at.is_some_and(|at| at <= now);
        if is_due(next.chores) || is_due(next.lease_until) {
            self.chores.notify_one();
        }
        if is_due(next.campaigns) {
            self.campaigns.notify_one();
        }
        let or_nothing = |taken: Result<Rest, StoreError>| {
            taken.unwrap_or_else(|error| {
                self.database_outages.record_failure(&error);
                Rest::Nothing
            })
        };
        let mut rest = Rest::Nothing;
        let [urgent, others, campaigns] = typical;
        for (lane, most_messages, most_waits, messages, waiting, typical) in [
            (
                Lane::Urgent,
                MAX_URGENT,
                MAX_URGENT,
                next.urgent_messages,
                next.urgent_waiting,
                urgent,
            ),
            (
                Lane::Direct,
                MAX_OTHERS,
                MAX_OTHERS,
                next.messages,
                next.waiting,
                others,
            ),
            (
                Lane::Campaign,
                MAX_CAMPAIGN_BATCHES,
                MAX_OTHERS,
                next.campaign_messages,
                next.campaign_waiting,
                campaigns,
            ),
        ] {
            if is_due(messages) {
                let taken = self
                    .take_messages(lane, most_messages, &mut typical.message)
                    .await;
                rest = rest.max(or_nothing(taken));
            }
            if is_due(waiting) {
                let taken = self.take_waiting(lane, most_waits, &mut typical.wait).await;
                rest = rest.max(or_nothing(taken));
            }
        }
        Ok(rest)
    }

    async fn take_messages(
        &self,
        lane: Lane,
        most: usize,
        typical_bytes: &mut usize,
    ) -> Result<Rest, StoreError> {
        let limit = self.limit(lane, most, *typical_bytes);
        if limit == 0 {
            return Ok(Rest::WithoutRoom);
        }
        let node = self.hub.lease.node();
        let messages = self.records.take_messages(node, lane, limit as u32).await?;
        let now = Time::now().millis;
        let items = messages.into_iter().map(|message| Item {
            node,
            wait: None,
            campaign_provider: None,
            due_at: now,
            portion: self.room_for(&message),
            message: Arc::new(message),
        });
        Ok(self.take_over(lane, items.collect(), limit, typical_bytes))
    }

    async fn take_waiting(
        &self,
        lane: Lane,
        most: usize,
        typical_bytes: &mut usize,
    ) -> Result<Rest, StoreError> {
        let limit = self.limit(lane, most, *typical_bytes);
        if limit == 0 {
            return Ok(Rest::WithoutRoom);
        }
        let node = self.hub.lease.node();
        let waits = self.records.take_waiting(node, lane, limit as u32).await?;
        let now = Time::now().millis;
        let items = waits.into_iter().map(|wait| {
            let last = wait.story.entries().last();
            let waited_until = last.and_then(|entry| entry.until);
            Item {
                node,
                campaign_provider: None,
                due_at: waited_until.map_or(now, |until| until.min(now)),
                portion: self.room_for(&wait.message),
                message: wait.message,
                wait: Some(Wait {
                    user: wait.user,
                    device: wait.device,
                    provider: wait.provider,
                    tries: wait.tries,
                    story: wait.story,
                }),
            }
        });
        Ok(self.take_over(lane, items.collect(), limit, typical_bytes))
    }

    /// How many waiting rows can currently be claimed and enqueued for `lane`.
    pub fn waiting_room(&self, lane: Lane, most: usize) -> usize {
        self.limit(lane, most, TYPICAL_BYTES)
    }

    /// Enqueues `DueWait` rows already claimed under `node` (e.g. `device_offline` rows claimed
    /// when a direct WebSocket connects or during PostgreSQL cross-node polling).
    pub fn enqueue_waiting(&self, node: crate::model::NodeId, waits: Vec<crate::store::DueWait>) {
        if waits.is_empty() {
            return;
        }
        let now = Time::now().millis;
        let mut by_lane: [Vec<Item>; 3] = Default::default();
        for wait in waits {
            let lane = wait.message.lane;
            let last = wait.story.entries().last();
            let waited_until = last.and_then(|entry| entry.until);
            by_lane[lane as usize].push(Item {
                node,
                campaign_provider: None,
                due_at: waited_until.map_or(now, |until| until.min(now)),
                portion: self.room_for(&wait.message),
                message: wait.message,
                wait: Some(Wait {
                    user: wait.user,
                    device: wait.device,
                    provider: wait.provider,
                    tries: wait.tries,
                    story: wait.story,
                }),
            });
        }
        for (lane, items) in Lane::ALL.iter().zip(by_lane) {
            if !items.is_empty() {
                self.enqueue(*lane, items);
            }
        }
    }

    /// How many rows there is room for.
    fn limit(&self, lane: Lane, most: usize, typical_bytes: usize) -> usize {
        if !self.hub.lease.allows_tries() {
            return 0;
        }
        let free = self.intake.budget.free(lane);
        most.min(free.count).min(free.bytes / typical_bytes)
    }

    fn room_for(&self, message: &Message) -> Portion {
        let size = Size {
            count: 1,
            bytes: message.memory(),
        };
        self.intake.budget.take_anyway(message.lane, size)
    }

    fn take_over(
        &self,
        lane: Lane,
        items: Vec<Item>,
        limit: usize,
        typical_bytes: &mut usize,
    ) -> Rest {
        let bytes = items.iter().map(|item| item.message.memory());
        if let Some(typical) = bytes.sum::<usize>().checked_div(items.len()) {
            *typical_bytes = typical;
        }
        let rest = if items.len() < limit {
            Rest::Nothing
        } else {
            Rest::More
        };
        self.enqueue(lane, items);
        rest
    }
}
