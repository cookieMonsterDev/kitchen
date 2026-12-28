//! What the backend learns through webhooks: whether channels have subscribers, and whether users are
//! online.

use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use futures_util::future::join_all;
use jiff::Timestamp;
use tokio::{
    sync::watch,
    time::{Instant, sleep, sleep_until},
};

use super::Node;
use crate::{codes::ClientError, config::OFFLINE, outgoing::vary, webhooks::Webhooks};

/// The most events that the backend gets with one request.
pub const MAX_EVENTS: usize = 100;

/// Time until the next look at something about which the backend learns right now.
pub const PAUSE: Duration = Duration::from_secs(1);

/// Requests with events that a node sends at the same time.
const MAX_REQUESTS: usize = 4;

/// Time between two looks for new events.
const INTERVAL: Duration = Duration::from_millis(500);

/// Time before events are sent again that the backend did not take.
const MIN_RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_RETRY_DELAY: Duration = Duration::from_mins(5);

/// What an event is about.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Subject {
    Channel(Arc<str>),
    User(Arc<str>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    pub subject: Subject,
    /// Whether the channel has subscribers, or the user is online.
    pub is_there: bool,
    /// When that was true.
    pub timestamp: Timestamp,
    /// When the user last had the first status of the list, in Unix seconds.
    pub last_active: Option<u64>,
}

/// Compares what is true on this node with what the backend knows. Something that has changed back
/// before the backend learned about it causes no event.
#[derive(Default)]
pub struct Events(Mutex<State>);

#[derive(Default)]
struct State {
    /// Without those that are not there as far as the backend knows, and that need no look.
    subjects: HashMap<Subject, Known>,
    due: BTreeSet<(Instant, Subject)>,
    taken: usize,
}

struct Known {
    /// What the backend was told last. `None` when nobody knows whether it got it.
    told: Option<bool>,
    /// When somebody has to look at it.
    due: Option<Instant>,
    is_taken: bool,
}

impl Events {
    /// Says that something may have changed. What is there is looked at now, and what is gone after
    /// `delay`, unless the backend already knows what is true, which `is_there` finds out.
    pub fn check(&self, subject: Subject, delay: Duration, is_there: impl FnOnce() -> bool) {
        let mut state = self.state();
        // Nobody else checks it now, so whoever is the last knows best.
        let is_there = is_there();
        let delay = if is_there { Duration::ZERO } else { delay };
        let known = state.subjects.get(&subject);
        let told = known.map_or(Some(false), |known| known.told);
        if told == Some(is_there) && known.is_none_or(|known| !known.is_taken) {
            state.forget_plan(subject);
        } else {
            state.plan(subject, Instant::now() + delay);
        }
    }

    /// Says that everything that was [checked](Self::check) can be looked at now.
    pub fn hurry(&self) {
        let mut state = self.state();
        let now = Instant::now();
        for (_, subject) in std::mem::take(&mut state.due) {
            state.plan(subject, now);
        }
    }

    /// Takes subjects that may have changed, each with what the backend knows about it. Nobody else
    /// gets them until [`Self::give_back`].
    pub fn take(&self) -> Vec<(Subject, Option<bool>)> {
        let mut state = self.state();
        let now = Instant::now();
        let mut taken = Vec::new();
        while taken.len() < MAX_EVENTS
            && let Some((due, _)) = state.due.first()
            && *due <= now
            && let Some((_, subject)) = state.due.pop_first()
        {
            let Some(known) = state.subjects.get_mut(&subject) else {
                continue;
            };
            known.due = None;
            if known.is_taken {
                state.plan(subject, now + PAUSE);
            } else {
                known.is_taken = true;
                taken.push((subject, known.told));
                state.taken += 1;
            }
        }
        taken
    }

    /// Ends what [`Self::take`] started. `told` is what the backend knows now. If nobody knows that,
    /// it has to be told again after `delay`.
    pub fn give_back(&self, subject: Subject, told: Option<bool>, delay: Duration) {
        let mut state = self.state();
        let Some(known) = state.subjects.get_mut(&subject) else {
            return;
        };
        known.told = told;
        known.is_taken = false;
        let is_due = known.due.is_some();
        state.taken -= 1;
        if is_due {
            return;
        }
        if told.is_none() {
            state.plan(subject, Instant::now() + delay);
        } else {
            state.forget_plan(subject);
        }
    }

    /// How many looks at a subject are planned or not finished yet.
    pub fn pending(&self) -> usize {
        let state = self.state();
        state.due.len() + state.taken
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl State {
    fn plan(&mut self, subject: Subject, due: Instant) {
        let known = self.subjects.entry(subject.clone()).or_insert(Known {
            told: Some(false),
            due: None,
            is_taken: false,
        });
        if let Some(earlier) = known.due.replace(due) {
            self.due.remove(&(earlier, subject.clone()));
        }
        self.due.insert((due, subject));
    }

    /// Nobody has to look at it, because the backend knows what is true.
    fn forget_plan(&mut self, subject: Subject) {
        let Some(known) = self.subjects.get_mut(&subject) else {
            return;
        };
        let due = known.due.take();
        if known.told == Some(false) {
            self.subjects.remove(&subject);
        }
        if let Some(due) = due {
            self.due.remove(&(due, subject));
        }
    }
}

impl Node {
    /// Lets the backend learn whether the channel has subscribers, if it wants to.
    pub(super) fn check_occupied(&self, channel: &str) {
        let namespace = self.config.namespaces.of(channel);
        let Some(namespace) = namespace.filter(|namespace| namespace.webhooks) else {
            return;
        };
        if self.feed(channel).is_some() {
            return;
        }
        if let Some(redis) = &self.redis {
            redis.check_occupied(channel);
            return;
        }
        let subject = Subject::Channel(channel.into());
        let is_there = || self.channels.contains(channel);
        self.events.check(subject, namespace.empty_delay, is_there);
    }

    /// Lets the backend learn that a user has come online or gone offline, if it wants to.
    pub(super) fn check_user(&self, user: &Arc<str>, is_online: bool) {
        if self.config.statuses.webhooks {
            let user = Subject::User(Arc::clone(user));
            self.events.check(user, Duration::ZERO, || is_online);
        }
    }

    /// Tells the backend what has changed, again and again. The node needs this once, on any thread.
    pub async fn run_webhooks(&self) {
        if let Some(webhooks) = &self.webhooks {
            let quiet_until = watch::Sender::new(Instant::now());
            let looking = tokio::sync::Mutex::default();
            let sending =
                (0..MAX_REQUESTS).map(|_| self.send_events(webhooks, &looking, &quiet_until));
            join_all(sending).await;
        }
    }

    /// Whoever has `looking` looks for events, so that a node without any asks Redis only once in each
    /// interval. `quiet_until` is how long the backend has asked not to get anything.
    async fn send_events(
        &self,
        webhooks: &Webhooks,
        looking: &tokio::sync::Mutex<()>,
        quiet_until: &watch::Sender<Instant>,
    ) {
        let mut delay = MIN_RETRY_DELAY;
        loop {
            let guard = looking.lock().await;
            let until = *quiet_until.borrow();
            if until > Instant::now() {
                // The answer to another request can ask for more time meanwhile.
                sleep_until(until).await;
                continue;
            }
            // While Redis cannot be reached, other nodes may still do it.
            let events = self.take_events().await.unwrap_or_default();
            if events.is_empty() {
                sleep(INTERVAL).await;
                continue;
            }
            // The next one looks at once, because there can be more.
            drop(guard);
            let result = webhooks.send(&events).await;
            let are_told = result.is_ok();
            let asked = result.err().and_then(|failure| failure.retry_after);
            let asked = asked.unwrap_or_default().min(MAX_RETRY_DELAY);
            let until = Instant::now() + asked;
            quiet_until.send_modify(|quiet_until| *quiet_until = until.max(*quiet_until));
            let pause = vary(delay).max(asked);
            // Otherwise they are sent again after some time, which does no harm.
            let _ = self.give_events_back(events, are_told, pause).await;
            if are_told {
                delay = MIN_RETRY_DELAY;
            } else {
                sleep(pause).await;
                delay = (delay * 2).min(MAX_RETRY_DELAY);
            }
        }
    }

    /// Takes what the backend does not know yet, as much as fits into one request.
    async fn take_events(&self) -> Result<Vec<Event>, ClientError> {
        if let Some(redis) = &self.redis {
            return Ok(redis.take_events().await?);
        }
        let mut events = Vec::new();
        for (subject, told) in self.events.take() {
            let (is_there, last_active) = match &subject {
                Subject::Channel(channel) => (self.channels.contains(channel), None),
                Subject::User(user) => {
                    let status = self.statuses.current(user);
                    (status.status != OFFLINE, status.last_active)
                }
            };
            if told == Some(is_there) {
                self.events.give_back(subject, told, Duration::ZERO);
            } else {
                events.push(Event {
                    subject,
                    is_there,
                    timestamp: Timestamp::now(),
                    last_active,
                });
            }
        }
        Ok(events)
    }

    /// Ends what [`Self::take_events`] started. If nobody knows whether the backend has them, they are
    /// sent again after `delay`.
    async fn give_events_back(
        &self,
        events: Vec<Event>,
        are_told: bool,
        delay: Duration,
    ) -> Result<(), ClientError> {
        if let Some(redis) = &self.redis {
            return Ok(redis.give_events_back(&events, are_told, delay).await?);
        }
        for event in events {
            let told = are_told.then_some(event.is_there);
            self.events.give_back(event.subject, told, delay);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use tokio::time::advance;

    use super::*;

    const DELAY: Duration = Duration::from_secs(10);

    fn news() -> Subject {
        Subject::Channel("news".into())
    }

    #[tokio::test(start_paused = true)]
    async fn what_changes_back_in_time_causes_no_event() {
        let events = Events::default();
        assert!(events.take().is_empty());
        events.check(news(), Duration::ZERO, || true);
        events.check(news(), DELAY, || false);
        // Clients can do that all the time, with any number of channels.
        assert!(events.state().subjects.is_empty());
        assert_eq!(events.pending(), 0);

        events.check(news(), Duration::ZERO, || true);
        assert_eq!(events.take(), [(news(), Some(false))]);
        events.give_back(news(), Some(true), Duration::ZERO);
        events.check(news(), DELAY, || false);
        assert!(events.take().is_empty());
        events.check(news(), Duration::ZERO, || true);
        assert_eq!(events.pending(), 0);

        events.check(news(), DELAY, || false);
        events.hurry();
        assert_eq!(events.take(), [(news(), Some(true))]);
        events.give_back(news(), Some(false), Duration::ZERO);
        assert!(events.state().subjects.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn two_requests_are_never_about_the_same() {
        let events = Events::default();
        events.check(news(), Duration::ZERO, || true);
        assert_eq!(events.take().len(), 1);
        events.check(news(), Duration::ZERO, || true);
        assert!(events.take().is_empty());
        assert_eq!(events.pending(), 2);
        // Nobody knows whether the backend got it.
        events.give_back(news(), None, DELAY);
        advance(PAUSE).await;
        assert_eq!(events.take(), [(news(), None)]);
        events.give_back(news(), None, DELAY);
        assert!(events.take().is_empty());
        advance(DELAY).await;
        assert_eq!(events.take(), [(news(), None)]);
    }

    #[tokio::test(start_paused = true)]
    async fn many_events_need_several_requests() {
        let events = Events::default();
        for number in 0..MAX_EVENTS + 1 {
            let user = Subject::User(number.to_string().into());
            events.check(user, Duration::ZERO, || true);
        }
        assert_eq!(events.take().len(), MAX_EVENTS);
        assert_eq!(events.take().len(), 1);
    }
}
