//! The messages that this node holds and has not loaded yet. Their memory is limited, with a part that
//! only urgent ones can use.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard},
};

use tokio::sync::{Notify, futures::Notified};

use super::{
    budget::{Budget, Portion, Size},
    clock::Time,
    delivery::History,
};
use crate::{
    locks,
    message::Message,
    model::{AppName, Lane, Millis, NodeId, ProviderKind},
    reason::Reason,
    store::Held,
    story::Story,
};

const MIB: usize = 1024 * 1024;

/// The last 2,000 messages and 4 MiB are only for urgent ones, and campaigns leave room for both
/// direct and urgent messages.
const LIMITS: [Size; 3] = [
    Size {
        count: 20_000,
        bytes: 24 * MIB,
    },
    Size {
        count: 18_000,
        bytes: 20 * MIB,
    },
    Size {
        count: 16_000,
        bytes: 16 * MIB,
    },
];

/// Room for messages, before they are stored with the lease of this node. It is free again when it is
/// dropped.
pub struct Reservation {
    pub(super) portion: Portion,
    pub(super) node: NodeId,
}

/// A message that waits for the loader.
pub struct Item {
    pub message: Arc<Message>,
    /// The number of this node that its row has.
    pub node: NodeId,
    pub wait: Option<Wait>,
    /// Provider of a campaign batch handed directly from the feeder, so backpressure and holds
    /// isolate providers within the same app.
    pub campaign_provider: Option<ProviderKind>,
    /// When it could have been sent, if there had been room.
    pub due_at: Millis,
    pub portion: Portion,
}

/// What is known of a delivery that waited in the table.
pub struct Wait {
    pub user: Box<str>,
    pub device: Box<str>,
    /// `Some` for a device-level wait (passed user rules 4–10); `None` for a whole-user wait.
    pub provider: Option<ProviderKind>,
    pub tries: u32,
    pub story: Story,
}

impl Item {
    /// What happened to its deliveries so far.
    pub fn history(&self, loaded_late: Reason) -> History {
        let wait = self.wait.as_ref();
        History {
            tries: wait.map_or(0, |wait| wait.tries),
            story: wait.map_or_else(Story::default, |wait| wait.story.clone()),
            since: self.due_at,
            loaded_late,
        }
    }

    /// The story of its row.
    pub fn story(&self) -> &Story {
        let wait = self.wait.as_ref();
        wait.map_or(&self.message.story, |wait| &wait.story)
    }

    /// What to give back when nothing of it was sent.
    pub fn held(&self) -> Held {
        let mut held = Held::default();
        match &self.wait {
            Some(wait) => {
                let (user, device) = (wait.user.clone(), wait.device.clone());
                held.waits.push((self.message.id, user, device));
            }
            None => held.messages.push(self.message.id),
        }
        held
    }
}

pub struct Intake {
    pub budget: Arc<Budget>,
    pub urgent: Queue,
    pub others: Queue,
    pub campaigns: Queue,
}

impl Default for Intake {
    fn default() -> Self {
        Self {
            budget: Budget::new(LIMITS),
            urgent: Queue::default(),
            others: Queue::default(),
            campaigns: Queue::default(),
        }
    }
}

impl Intake {
    pub fn queue(&self, lane: Lane) -> &Queue {
        match lane {
            Lane::Urgent => &self.urgent,
            Lane::Direct => &self.others,
            Lane::Campaign => &self.campaigns,
        }
    }
}

/// Messages in the order in which they came, for each app. The apps take turns, so that one with many
/// messages does not hold back the others.
#[derive(Default)]
pub struct Queue {
    state: Mutex<State>,
    added: Notify,
}

#[derive(Default)]
struct State {
    apps: HashMap<AppName, VecDeque<Item>>,
    /// The apps that have messages.
    turns: VecDeque<AppName>,
    /// When the targets of an app held back its messages last, and why.
    holds: HashMap<AppName, (Millis, Reason)>,
    is_closed: bool,
}

impl State {
    fn reason_since(&self, app: &AppName, due_at: Millis) -> Reason {
        let held = self.holds.get(app).filter(|(at, _)| *at >= due_at);
        held.map_or(Reason::ServerBusy, |(_, reason)| *reason)
    }
}

impl Queue {
    /// Returns the items if the queue is closed.
    pub fn push(&self, items: Vec<Item>) -> Result<(), Vec<Item>> {
        let mut state = self.lock();
        if state.is_closed {
            return Err(items);
        }
        for item in items {
            let State { apps, turns, .. } = &mut *state;
            let app = &item.message.app;
            if !apps.contains_key(app) {
                apps.insert(app.clone(), VecDeque::new());
            }
            let queue = apps.get_mut(app).expect("inserted above");
            if queue.is_empty() {
                turns.push_back(app.clone());
            }
            queue.push_back(item);
        }
        drop(state);
        self.added.notify_waiters();
        Ok(())
    }

    /// Moves messages with at most this many recipients together into `batch`, but always one if there
    /// is one. An app keeps its messages while there is a reason to hold back the next one. For
    /// campaign batches tagged with a provider, a held provider does not block batches of other
    /// providers in the same app.
    pub fn take(
        &self,
        recipients: usize,
        mut hold: impl FnMut(&Item) -> Option<Reason>,
        batch: &mut Vec<Item>,
    ) {
        let State {
            apps, turns, holds, ..
        } = &mut *self.lock();
        let turn = recipients.div_ceil(turns.len().max(1));
        let mut room = recipients;
        let mut skipped = 0;
        while room > 0 && skipped < turns.len() {
            let Some(app) = turns.pop_front() else { return };
            let queue = apps.get_mut(&app).expect("it has messages");
            let first_ready = if queue.front().and_then(&mut hold).is_none() {
                Some(0)
            } else if queue
                .front()
                .is_some_and(|item| item.campaign_provider.is_some())
            {
                queue.iter().position(|item| hold(item).is_none())
            } else {
                None
            };
            let Some(mut next_index) = first_ready else {
                if let Some(reason) = queue.front().and_then(&mut hold) {
                    holds.insert(app.clone(), (Time::now().millis, reason));
                }
                turns.push_back(app);
                skipped += 1;
                continue;
            };
            skipped = 0;
            let mut rest_of_turn = turn;
            while rest_of_turn > 0 {
                let Some(item) = queue.get(next_index) else {
                    break;
                };
                if hold(item).is_some() {
                    if item.campaign_provider.is_some() {
                        next_index += 1;
                        continue;
                    }
                    break;
                }
                let count = item.message.recipients.len();
                if count > room && !batch.is_empty() {
                    turns.push_front(app);
                    return;
                }
                let taken = queue.remove(next_index).expect("index is in bounds");
                batch.push(taken);
                room = room.saturating_sub(count.max(1));
                rest_of_turn = rest_of_turn.saturating_sub(count.max(1));
            }
            if !queue.is_empty() {
                turns.push_back(app);
            }
        }
    }

    /// Number of queued non-waiting campaign batches for `(app, provider)` (including untagged
    /// batches taken back from the database for `app`).
    pub fn count_for(&self, app: &AppName, provider: ProviderKind) -> usize {
        let state = self.lock();
        state.apps.get(app).map_or(0, |items| {
            items
                .iter()
                .filter(|item| {
                    item.wait.is_none()
                        && item.campaign_provider.is_none_or(|other| other == provider)
                })
                .count()
        })
    }

    pub fn is_empty(&self) -> bool {
        self.lock().turns.is_empty()
    }

    /// Why a message was not taken yet that is due since this time.
    pub fn reason_since(&self, app: &AppName, due_at: Millis) -> Reason {
        self.lock().reason_since(app, due_at)
    }

    /// Why the next message of an app was not taken yet, and those after it.
    pub fn reason_now(&self, app: &AppName) -> Reason {
        let state = self.lock();
        let next = state.apps.get(app).and_then(VecDeque::front);
        next.map_or(Reason::ServerBusy, |item| {
            state.reason_since(app, item.due_at)
        })
    }

    /// Whether messages of an app wait here.
    pub fn has(&self, app: &AppName) -> bool {
        let state = self.lock();
        state.apps.get(app).is_some_and(|items| !items.is_empty())
    }

    /// Resolves the next time that something is added.
    pub fn added(&self) -> Notified<'_> {
        self.added.notified()
    }

    /// Takes nothing more, and returns what is left.
    pub fn close(&self) -> Vec<Item> {
        let mut state = self.lock();
        state.is_closed = true;
        state.turns.clear();
        state.apps.drain().flat_map(|(_, items)| items).collect()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        locks::lock(&self.state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{message, user};

    fn item(app: &str, recipients: usize) -> Item {
        let recipients = (0..recipients).map(|number| user(&number.to_string()));
        let message = Message {
            app: app.into(),
            ..message(recipients)
        };
        Item {
            node: 1,
            wait: None,
            campaign_provider: None,
            due_at: 0,
            portion: Budget::new(LIMITS).take_anyway(Lane::Direct, Size::default()),
            message: Arc::new(message),
        }
    }

    fn queue(items: impl IntoIterator<Item = Item>) -> Queue {
        let queue = Queue::default();
        assert!(queue.push(items.into_iter().collect()).is_ok());
        queue
    }

    /// The apps and recipients of the messages of a batch.
    fn take(queue: &Queue, recipients: usize, held: &str) -> Vec<(String, usize)> {
        let mut batch = Vec::new();
        let hold = |item: &Item| (*item.message.app == *held).then_some(Reason::ProviderBusy);
        queue.take(recipients, hold, &mut batch);
        let name = |item: &Item| (item.message.app.to_string(), item.message.recipients.len());
        batch.iter().map(name).collect()
    }

    fn named(expected: &[(&str, usize)]) -> Vec<(String, usize)> {
        let names = expected.iter();
        names.map(|(app, count)| ((*app).into(), *count)).collect()
    }

    #[test]
    fn the_last_room_is_only_for_urgent_messages() {
        for (count, bytes, expected) in [(1000, 1000, 18), (100, MIB, 20)] {
            let budget = Intake::default().budget;
            let size = Size { count, bytes };
            let mut portions = Vec::new();
            while let Some(portion) = budget.try_take(Lane::Direct, size) {
                portions.push(portion);
            }
            assert_eq!(portions.len(), expected);
            assert!(budget.try_take(Lane::Urgent, size).is_some());
        }
    }

    #[test]
    fn an_app_with_many_messages_does_not_hold_back_the_others() {
        let busy = (0..1000).map(|_| item("busy", 1));
        let queue = queue(busy.chain([item("shop", 1), item("chat", 2)]));
        let batch = take(&queue, 90, "");
        assert_eq!(batch.len(), 89);
        assert!(batch.contains(&("shop".into(), 1)));
        assert!(batch.contains(&("chat".into(), 2)));
    }

    #[test]
    fn a_batch_has_no_more_recipients_than_allowed() {
        let queue = queue([item("shop", 600), item("shop", 400), item("shop", 1)]);
        assert_eq!(
            take(&queue, 1000, ""),
            named(&[("shop", 600), ("shop", 400)])
        );
        assert_eq!(take(&queue, 1000, ""), named(&[("shop", 1)]));
        assert!(queue.is_empty());
        assert!(take(&queue, 1000, "").is_empty());
    }

    #[test]
    fn a_message_that_does_not_fit_is_the_first_of_the_next_batch() {
        let queue = queue([item("shop", 600), item("shop", 600), item("chat", 10)]);
        assert_eq!(
            take(&queue, 1000, ""),
            named(&[("shop", 600), ("chat", 10)])
        );
        assert_eq!(take(&queue, 500, ""), named(&[("shop", 600)]));
    }

    #[test]
    fn an_app_that_is_held_keeps_its_messages() {
        let queue = queue([item("shop", 1), item("chat", 1), item("shop", 1)]);
        assert_eq!(take(&queue, 1000, "shop"), named(&[("chat", 1)]));
        assert!(take(&queue, 1000, "shop").is_empty());
        assert_eq!(take(&queue, 1000, ""), named(&[("shop", 1), ("shop", 1)]));
    }

    #[test]
    fn a_closed_queue_gives_everything_back() {
        let queue = queue([item("shop", 1), item("chat", 1)]);
        assert_eq!(queue.close().len(), 2);
        assert_eq!(queue.push(vec![item("shop", 1)]).unwrap_err().len(), 1);
        assert!(queue.is_empty());
    }
}
