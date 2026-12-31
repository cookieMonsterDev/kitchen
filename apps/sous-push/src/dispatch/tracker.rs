//! Knows which deliveries of a message are still on their way, so that its end is stored once, and so
//! that nothing of it is lost when a part of the node lets go of it.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use super::{
    budget::{Portion, Size},
    clock::Time,
    delivery::Delivery,
    intake::Item,
    recorder::Inbox,
};
use crate::{
    campaigns::postponed::PostponedBatch,
    locks,
    message::{Ended, Message},
    model::{NodeId, now},
    reason::Reason,
    store::{Finished, GoneActivityToken, GoneDevice, Held, NewWait, Partial, Stuck},
    story::{Story, Words},
    webhooks::Event,
};

/// Results that are stored in one transaction, and at most those of one message.
pub const MAX_ROWS: usize = 1_000;

/// About the memory of a delivery between the loader and the recorder: its device, its request and its
/// result.
pub const DELIVERY_BYTES: usize = 1024;

/// Something that the recorder has to store.
pub struct Note {
    pub node: NodeId,
    pub what: What,
    /// The memory that is free again when it is stored.
    pub portion: Option<Portion>,
}

pub enum What {
    Finished(Finished),
    Partial(Partial),
    Wait(NewWait, Option<Event>),
    /// Campaign recipients postponed to delayed `open_messages` batches grouped by wake-up time.
    Postponed(Vec<PostponedBatch>),
    /// The provider says that the address of a delivery does not exist any more.
    Gone(Box<Gone>),
    /// APNs reported a dead Live Activity token (`410`). Deletes only the `activities` row.
    GoneActivity(Box<GoneActivity>),
    /// Goes back to the table, after the results before it.
    GivenBack(Held, Reason),
    /// Goes back like that, but not at once.
    Stuck(Stuck),
    /// The first result of a message with several deliveries. If the others need long, it is stored
    /// before them.
    Begun(Weak<Tracked>),
}

pub struct Gone {
    pub delivery: Delivery,
    pub device: GoneDevice,
    pub answer: Words,
    /// When the answer came.
    pub at: Time,
}

pub struct GoneActivity {
    pub delivery: Delivery,
    pub token: GoneActivityToken,
    pub answer: Words,
    /// When the answer came.
    pub at: Time,
}

impl Note {
    /// About the rows that it writes.
    pub fn rows(&self) -> usize {
        match &self.what {
            What::Finished(finished) => finished.deliveries.len() + 1,
            What::Partial(partial) => partial.deliveries.len() + 1,
            What::Postponed(batches) => batches.len().max(1),
            What::Wait(..)
            | What::Gone(_)
            | What::GoneActivity(_)
            | What::GivenBack(..)
            | What::Stuck(_) => 1,
            What::Begun(_) => 0,
        }
    }
}

/// A message, or a delivery that waited, that this node works on. All its deliveries share it. When the
/// last one is dropped before all have ended, the rest goes back to the table.
///
/// The last note of a message gives up its lease, so the recorder must get all others before it.
/// They go to the inbox while the progress is locked. The last one can take its time.
pub struct Tracked {
    pub message: Arc<Message>,
    pub node: NodeId,
    /// User and device of a delivery that waited in the table. Then nothing else of the message is
    /// here.
    row: Option<(Box<str>, Box<str>)>,
    progress: Mutex<Progress>,
    inbox: Arc<Inbox>,
}

#[derive(Default)]
struct Progress {
    /// Deliveries without an end, and one for the loader until it is done with the message.
    open: usize,
    ended: Vec<Ended>,
    /// Whether something of the message ended or waits already, in the table.
    is_partial: bool,
    /// For a row from `waiting`: whether a replacement wait with the same key already deleted it.
    wait_released: bool,
    is_given_back: bool,
    /// Set when the loader made a mistake: whether the story of the row tells that already.
    is_told: Option<bool>,
    is_concluded: bool,
    portion: Option<Portion>,
}

impl Tracked {
    /// `is_partial` says that some deliveries ended or wait since an earlier time.
    pub fn new(item: &Item, is_partial: bool, inbox: &Arc<Inbox>) -> Arc<Self> {
        let wait = item.wait.as_ref();
        Arc::new(Self {
            message: Arc::clone(&item.message),
            node: item.node,
            row: wait.map(|wait| (wait.user.clone(), wait.device.clone())),
            progress: Mutex::new(Progress {
                open: 1,
                is_partial,
                ..Progress::default()
            }),
            inbox: Arc::clone(inbox),
        })
    }

    /// Whether it came from the table of deliveries that wait.
    pub fn was_waiting(&self) -> bool {
        self.row.is_some()
    }

    /// Holds the memory of deliveries until their results are stored.
    pub fn hold(&self, portion: Portion) {
        let mut progress = self.lock();
        match &mut progress.portion {
            Some(held) => held.merge(portion),
            None => progress.portion = Some(portion),
        }
    }

    /// Expects the ends of more deliveries. Called before anybody else has them.
    pub fn add(&self, deliveries: usize) {
        self.lock().open += deliveries;
    }

    /// The loader is done with the message.
    pub fn loaded(&self, notes: &mut Vec<Note>) {
        let mut progress = self.lock();
        progress.open -= 1;
        self.conclude_if_over(&mut progress, notes);
    }

    pub fn end(self: &Arc<Self>, ended: Ended, notes: &mut Vec<Note>) {
        let mut progress = self.lock();
        progress.open -= 1;
        progress.ended.push(ended);
        if progress.open == 0 {
            self.conclude_if_over(&mut progress, notes);
        } else if progress.ended.len() >= MAX_ROWS {
            self.inbox
                .add(&mut Vec::from_iter(self.part(&mut progress)));
        } else if progress.ended.len() == 1 {
            notes.push(self.note(What::Begun(Arc::downgrade(self)), None));
        }
    }

    /// A delivery waits in the table from now on.
    pub fn store_wait(&self, mut wait: NewWait, event: Option<Event>, notes: &mut Vec<Note>) {
        let mut progress = self.lock();
        progress.open -= 1;
        progress.is_partial = true;
        if let Some((_, row_device)) = &self.row {
            if wait.device == *row_device {
                wait.was_waiting = true;
                progress.wait_released = true;
            } else {
                // Whole-user wait fanning out to a device wait: keep the user wait row leased
                // until all devices of this user have settled in `conclude_if_over`.
                wait.was_waiting = false;
            }
        }
        let portion = split(&mut progress, 1);
        let wait = self.note(What::Wait(wait, event), portion);
        self.inbox.add(&mut vec![wait]);
        self.conclude_if_over(&mut progress, notes);
    }

    /// Accounts for one campaign recipient that has been collected into a postponed batch during
    /// loading. The memory portion stays held until [`Self::store_postponed`] flushes all batches.
    pub fn postpone_one(&self) {
        self.lock().open -= 1;
    }

    /// Flushes grouped postponed campaign batches into `notes` (before `loaded` concludes the
    /// batch), marking the original batch partial so its lease is only released after the
    /// postponed rows are inserted.
    pub fn store_postponed(&self, batches: Vec<PostponedBatch>, notes: &mut Vec<Note>) {
        if batches.is_empty() {
            return;
        }
        let recipients: usize = batches.iter().map(|batch| batch.recipients.len()).sum();
        let mut progress = self.lock();
        progress.is_partial = true;
        let portion = split(&mut progress, recipients);
        notes.push(self.note(What::Postponed(batches), portion));
    }

    /// A delivery is not sent by this node, because it stops.
    pub fn give_back(&self) {
        let mut progress = self.lock();
        progress.open -= 1;
        progress.is_given_back = true;
    }

    /// The loader made a mistake, so nobody knows what is left of the message. It goes back when all
    /// that was sent has an end, but it is not due at once. `story` is that of its row.
    pub fn put_off(&self, story: &Story) {
        self.give_back();
        let mistake = Some(Reason::InternalError.into());
        let mut entries = story.entries().iter();
        self.lock().is_told = Some(entries.any(|entry| entry.reason == mistake));
    }

    /// The results so far, if there are some and others are still missing.
    pub fn take_part(&self) -> Option<Note> {
        let mut progress = self.lock();
        if progress.is_concluded {
            return None;
        }
        self.part(&mut progress)
    }

    fn part(&self, progress: &mut Progress) -> Option<Note> {
        if progress.ended.is_empty() {
            return None;
        }
        progress.is_partial = true;
        let deliveries = std::mem::take(&mut progress.ended);
        let portion = split(progress, deliveries.len());
        Some(self.partial(deliveries, false, false, portion))
    }

    fn conclude_if_over(&self, progress: &mut Progress, notes: &mut Vec<Note>) {
        if progress.open > 0 || progress.is_given_back {
            return;
        }
        progress.is_concluded = true;
        let deliveries = std::mem::take(&mut progress.ended);
        let portion = progress.portion.take();
        if self.row.is_some() {
            // Without a replacement wait of the same key, delete the waiting row now (even when
            // `deliveries` is empty because every fanned-out device became a device wait).
            if !deliveries.is_empty() || !progress.wait_released {
                notes.push(self.partial(deliveries, true, false, portion));
            }
        } else if progress.is_partial {
            notes.push(self.partial(deliveries, false, true, portion));
        } else {
            let ends = deliveries.iter().map(|ended| ended.finished_at);
            let finished = Finished {
                message: Arc::clone(&self.message),
                finished_at: ends.max().unwrap_or_else(now),
                deliveries,
            };
            notes.push(self.note(What::Finished(finished), portion));
        }
    }

    fn partial(
        &self,
        deliveries: Vec<Ended>,
        were_waiting: bool,
        gives_up_lease: bool,
        portion: Option<Portion>,
    ) -> Note {
        let partial = Partial {
            message: Arc::clone(&self.message),
            deliveries,
            were_waiting,
            gives_up_lease,
        };
        self.note(What::Partial(partial), portion)
    }

    fn note(&self, what: What, portion: Option<Portion>) -> Note {
        Note {
            node: self.node,
            what,
            portion,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Progress> {
        locks::lock(&self.progress)
    }
}

/// The memory of this many deliveries.
fn split(progress: &mut Progress, count: usize) -> Option<Portion> {
    let portion = progress.portion.as_mut()?;
    Some(portion.split(Size {
        count,
        bytes: count * DELIVERY_BYTES,
    }))
}

impl Drop for Tracked {
    fn drop(&mut self) {
        let progress = self.progress.get_mut();
        let progress = progress.unwrap_or_else(PoisonError::into_inner);
        if progress.is_concluded {
            return;
        }
        let mut progress = std::mem::take(progress);
        let mut notes = Vec::from_iter(self.part(&mut progress));
        let portion = progress.portion.take();
        let wait = self.row.take();
        if let Some(is_told) = progress.is_told {
            let stuck = Stuck {
                message: Arc::clone(&self.message),
                wait,
                is_told,
            };
            notes.push(self.note(What::Stuck(stuck), portion));
            return self.inbox.add(&mut notes);
        }
        let mut held = Held::default();
        match wait {
            Some((user, device)) => held.waits.push((self.message.id, user, device)),
            None => held.messages.push(self.message.id),
        }
        // Those that nobody gave back were with a connection.
        let reason = match progress.open {
            0 => Reason::ServerRestarted,
            _ => Reason::NodeStopped,
        };
        notes.push(self.note(What::GivenBack(held, reason), portion));
        self.inbox.add(&mut notes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        dispatch::{budget::Budget, intake::Wait},
        model::{Lane, Status},
        story::Entry,
        testing::{ended, message, user},
    };

    /// A message for this many users, and what it holds of the budget.
    fn tracked(deliveries: usize, wait: Option<Wait>) -> (Arc<Tracked>, Arc<Inbox>, Arc<Budget>) {
        let budget = Budget::new(
            [Size {
                count: 1000,
                bytes: 1 << 20,
            }; 3],
        );
        let inbox = Arc::new(Inbox::default());
        let item = Item {
            message: Arc::new(message(
                (0..deliveries).map(|number| user(&number.to_string())),
            )),
            node: 1,
            wait,
            campaign_provider: None,
            due_at: now(),
            portion: budget.take_anyway(Lane::Direct, Size::default()),
        };
        let tracked = Tracked::new(&item, false, &inbox);
        tracked.add(deliveries);
        let size = Size {
            count: deliveries,
            bytes: deliveries * DELIVERY_BYTES,
        };
        tracked.hold(budget.take_anyway(Lane::Direct, size));
        (tracked, inbox, budget)
    }

    fn accepted(number: usize) -> Ended {
        ended(&number.to_string(), "phone", Status::Accepted, None)
    }

    fn new_wait(tracked: &Tracked) -> NewWait {
        NewWait {
            message: Arc::clone(&tracked.message),
            user: "0".into(),
            device: "phone".into(),
            provider: None,
            due_at: now(),
            reason: Reason::NoAnswer,
            tries: 1,
            story: Story::default(),
            was_waiting: tracked.was_waiting(),
        }
    }

    fn some_wait() -> Option<Wait> {
        Some(Wait {
            user: "0".into(),
            device: "phone".into(),
            provider: Some(crate::model::ProviderKind::Apns),
            tries: 1,
            story: Story::default(),
        })
    }

    /// What each note is, with the number of its deliveries.
    fn kinds(notes: &[Note]) -> Vec<String> {
        let kind = |note: &Note| match &note.what {
            What::Finished(finished) => format!("finished {}", finished.deliveries.len()),
            What::Partial(partial) => format!(
                "partial {} waiting={} over={}",
                partial.deliveries.len(),
                partial.were_waiting,
                partial.gives_up_lease
            ),
            What::Wait(..) => "wait".into(),
            What::Postponed(batches) => format!("postponed {}", batches.len()),
            What::Gone(_) => "gone".into(),
            What::GoneActivity(_) => "gone_activity".into(),
            What::GivenBack(held, reason) => {
                format!("back {} {} {reason}", held.messages.len(), held.waits.len())
            }
            What::Stuck(stuck) => format!(
                "stuck waiting={} told={}",
                stuck.wait.is_some(),
                stuck.is_told
            ),
            What::Begun(_) => "begun".into(),
        };
        notes.iter().map(kind).collect()
    }

    fn all(inbox: &Inbox) -> Vec<Note> {
        let mut notes = Vec::new();
        inbox.take(&mut notes);
        notes
    }

    #[test]
    fn a_message_finishes_once_when_all_have_ended() {
        let (tracked, inbox, budget) = tracked(2, None);
        let mut notes = Vec::new();
        tracked.end(accepted(0), &mut notes);
        tracked.loaded(&mut notes);
        assert_eq!(kinds(&notes), ["begun"]);
        tracked.end(accepted(1), &mut notes);
        assert_eq!(kinds(&notes), ["begun", "finished 2"]);
        drop(tracked);
        assert!(all(&inbox).is_empty());
        assert_eq!(budget.used().count, 2);
        drop(notes);
        assert_eq!(budget.used(), Size::default());
    }

    #[test]
    fn a_message_without_deliveries_on_the_way_ends_with_the_loader() {
        let (tracked, ..) = tracked(1, None);
        let mut notes = Vec::new();
        tracked.end(accepted(0), &mut notes);
        notes.clear();
        tracked.loaded(&mut notes);
        assert_eq!(kinds(&notes), ["finished 1"]);
    }

    #[test]
    fn results_that_were_stored_early_make_the_end_a_part() {
        let (tracked, _, budget) = tracked(3, None);
        let mut notes = Vec::new();
        tracked.loaded(&mut notes);
        assert!(tracked.take_part().is_none());
        tracked.end(accepted(0), &mut notes);
        let part = Vec::from_iter(tracked.take_part());
        assert_eq!(kinds(&part), ["partial 1 waiting=false over=false"]);
        drop(part);
        assert_eq!(budget.used().count, 2);
        assert!(tracked.take_part().is_none());
        notes.clear();
        tracked.end(accepted(1), &mut notes);
        tracked.end(accepted(2), &mut notes);
        assert_eq!(
            kinds(&notes),
            ["begun", "partial 2 waiting=false over=true"]
        );
        assert!(tracked.take_part().is_none());
    }

    #[test]
    fn a_delivery_that_waits_is_stored_before_the_message_is_let_go() {
        let (tracked, inbox, _) = tracked(2, None);
        let mut notes = Vec::new();
        tracked.loaded(&mut notes);
        tracked.end(accepted(1), &mut notes);
        tracked.store_wait(new_wait(&tracked), None, &mut notes);
        assert_eq!(kinds(&all(&inbox)), ["wait"]);
        assert_eq!(
            kinds(&notes),
            ["begun", "partial 1 waiting=false over=true"]
        );
    }

    #[test]
    fn a_delivery_that_waited_never_gives_up_the_lease_of_its_message() {
        let mut notes = Vec::new();
        let (first, ..) = tracked(1, some_wait());
        first.loaded(&mut notes);
        first.end(accepted(0), &mut notes);
        let (second, inbox, _) = tracked(1, some_wait());
        second.loaded(&mut notes);
        second.store_wait(new_wait(&second), None, &mut notes);
        drop(second);
        assert_eq!(kinds(&notes), ["partial 1 waiting=true over=false"]);
        assert_eq!(kinds(&all(&inbox)), ["wait"]);
    }

    #[test]
    fn a_large_message_is_stored_in_parts() {
        let (tracked, inbox, _) = tracked(MAX_ROWS + 1, None);
        let mut notes = Vec::new();
        tracked.loaded(&mut notes);
        for number in 0..=MAX_ROWS {
            tracked.end(accepted(number), &mut notes);
        }
        assert_eq!(
            kinds(&notes),
            ["begun", "partial 1 waiting=false over=true"]
        );
        let part = "partial 1000 waiting=false over=false";
        assert_eq!(kinds(&all(&inbox)), [part]);
    }

    #[test]
    fn what_was_not_sent_goes_back_after_the_results() {
        let (tracked, inbox, budget) = tracked(2, None);
        tracked.loaded(&mut Vec::new());
        tracked.end(accepted(0), &mut Vec::new());
        tracked.give_back();
        drop(tracked);
        let notes = all(&inbox);
        assert_eq!(
            kinds(&notes),
            [
                "partial 1 waiting=false over=false",
                "back 1 0 server_restarted"
            ]
        );
        assert_eq!(budget.used().count, 2);
        drop(notes);
        assert_eq!(budget.used(), Size::default());
    }

    #[test]
    fn a_message_with_a_mistake_is_put_off_after_its_results() {
        let mut told = Story::default();
        told.push(Entry::waiting(1, Reason::InternalError, None));
        for (wait, story, expected) in [
            (None, Story::default(), "stuck waiting=false told=false"),
            (some_wait(), told, "stuck waiting=true told=true"),
        ] {
            let (tracked, inbox, _) = tracked(2, wait);
            tracked.put_off(&story);
            let mut notes = Vec::new();
            // One of them was on its way, and the other one got lost.
            tracked.end(accepted(0), &mut notes);
            assert_eq!(kinds(&notes), ["begun"]);
            drop(tracked);
            assert_eq!(kinds(&all(&inbox))[1..], [expected]);
        }
    }

    #[test]
    fn a_delivery_that_a_connection_loses_goes_back() {
        for (wait, expected) in [
            (None, "back 1 0 node_stopped"),
            (some_wait(), "back 0 1 node_stopped"),
        ] {
            let (tracked, inbox, _) = tracked(1, wait);
            tracked.loaded(&mut Vec::new());
            drop(tracked);
            assert_eq!(kinds(&all(&inbox)), [expected]);
        }
    }
}
