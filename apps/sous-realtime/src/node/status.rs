//! The status of users, combined from all their connections. The app names the statuses, such as
//! `online` and `away`. Only `offline` is that of the server.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::SeqCst},
    },
    time::Duration,
};

use bytes::Bytes;
use serde::Serialize;
use tokio::time::Instant;
use uuid::Uuid;

use super::{
    Node,
    agenda::{Agenda, Clock, WINDOW},
    stripes::Stripes,
};
use crate::{
    access::unix_seconds,
    codes::ClientError,
    config::{OFFLINE, StatusSettings},
};

/// Which status each user has, and what the watchers know about it.
pub struct Statuses {
    names: Vec<String>,
    offline_delay: Duration,
    /// The most users in one stripe that are remembered while they are offline.
    max_remembered: usize,
    stripes: Stripes<Stripe>,
    /// The number of the last message, whoever it is about.
    number: AtomicU64,
    clock: Clock,
}

#[derive(Default)]
struct Stripe {
    records: HashMap<Arc<str>, Record>,
    agenda: Agenda<(Chore, Arc<str>)>,
    /// Those who are offline, from the one who has been for the longest time.
    offline: BTreeSet<(Instant, Arc<str>)>,
}

/// What is due for a user.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Chore {
    /// The watchers learn what has changed.
    Tell,
    /// The status of a connection that ended no longer counts, unless the connection came back.
    Leave,
}

/// The place of a status in the list of the configuration.
type Index = u8;

#[derive(Default)]
struct Record {
    /// Empty while the user is offline.
    contributions: Vec<Contribution>,
    /// When a connection had the first status of the list for the last time, in Unix seconds.
    last_active: Option<u64>,
    /// What others see instead of the truth, while they may not know it.
    hidden: Option<Seen>,
    /// Whether others may not know the status, when Redis decides what they see. The node only says it
    /// again after Redis has lost it.
    is_hidden_in_redis: bool,
    /// What the watchers know.
    told: Seen,
    /// Whether the user was online when somebody was last told about that.
    was_online: bool,
    /// Whether [`Chore::Tell`] is on the agenda.
    is_planned: bool,
    /// Whether [`Chore::Leave`] is on the agenda. It may find that the connection came back.
    is_leaving: bool,
    /// The place in [`Stripe::offline`].
    offline_since: Option<Instant>,
}

/// The status that a connection of the user has.
struct Contribution {
    connection: Uuid,
    status: Index,
    /// Until when the status counts although the connection has ended. It may come back.
    until: Option<Instant>,
    /// The `until` of the connection whose place this one took, as long as the client has not said
    /// which status it has.
    taken: Option<Instant>,
}

/// A status as others see it. By default the user is offline, and more is not known.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Seen {
    status: Option<Index>,
    last_active: Option<u64>,
}

/// The status of a user, as JSON has it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Status {
    pub status: String,
    /// Missing while the status is the first of the list, and when it never was as far as the
    /// node remembers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_active: Option<u64>,
    /// Whether watchers see somebody who is offline. Only the backend learns that.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
}

/// The statuses of some users, by their IDs.
pub fn to_json<'a>(statuses: impl IntoIterator<Item = (&'a str, &'a Status)>) -> Bytes {
    let statuses: BTreeMap<_, _> = statuses.into_iter().collect();
    let json = serde_json::to_vec(&statuses);
    json.expect("strings and numbers can be written as JSON")
        .into()
}

impl Statuses {
    pub fn new(settings: &StatusSettings) -> Self {
        Self {
            names: settings.names.clone(),
            offline_delay: settings.offline_delay,
            max_remembered: settings.max_remembered.get().div_ceil(Stripes::<()>::COUNT),
            stripes: Stripes::default(),
            number: AtomicU64::default(),
            clock: Clock::default(),
        }
    }

    pub fn is_enabled(&self) -> bool {
        !self.names.is_empty()
    }

    /// Adds a connection of the user. It takes the place of the last one that ended, if that was a
    /// moment ago, so that a reconnect changes nothing. If there is none, it has the status that the
    /// user has already, here and `elsewhere`, or else the first one. `is_hidden` changes whether
    /// others may know about it, if it is there.
    pub fn enter(
        &self,
        user: &Arc<str>,
        connection: Uuid,
        is_hidden: Option<bool>,
        elsewhere: Option<&str>,
    ) {
        let elsewhere = elsewhere.and_then(|name| self.index_of(name));
        self.change(user, |record| {
            // This comes first, so that others cannot see that a hidden user has just come.
            if let Some(is_hidden) = is_hidden {
                record.hide(is_hidden);
            }
            let ended = record.contributions.iter_mut();
            let ended = ended.filter(|other| other.until.is_some());
            if let Some(ended) = ended.max_by_key(|other| other.until) {
                ended.connection = connection;
                ended.taken = ended.until.take();
            } else {
                let known = record.status().into_iter().chain(elsewhere);
                let status = known.min().unwrap_or_default();
                // Most users have one connection.
                record.contributions.reserve_exact(1);
                record.contributions.push(Contribution {
                    connection,
                    status,
                    until: None,
                    taken: None,
                });
            }
        });
    }

    /// Ends what [`Self::enter`] started, unless another connection comes soon.
    pub fn leave(&self, user: &Arc<str>, connection: Uuid) {
        let until = Instant::now() + self.offline_delay;
        self.change(user, |record| {
            if let Some(own) = record.contribution(connection) {
                own.until = Some(until);
            }
        });
    }

    /// Gives a connection of the user another status. Returns whether there is one with this name.
    pub fn set(&self, user: &Arc<str>, connection: Uuid, name: &str) -> bool {
        let Some(status) = self.index_of(name) else {
            return false;
        };
        self.change(user, |record| {
            let Some(own) = record.contribution(connection) else {
                return;
            };
            let earlier = std::mem::replace(&mut own.status, status);
            let taken = own.taken.take().filter(|until| *until > Instant::now());
            // When several devices reconnect, one can have taken the place of another. What it says
            // then shows which place was its own, and the other device still finds the right one.
            if let Some(until) = taken
                && earlier != status
            {
                let others = record.contributions.iter_mut();
                let places = others.filter(|other| other.until.is_some() && other.status == status);
                if let Some(own_place) = places.max_by_key(|other| other.until) {
                    own_place.status = earlier;
                    own_place.until = Some(until);
                }
            }
        });
        true
    }

    fn index_of(&self, name: &str) -> Option<Index> {
        let names = (0..).zip(&self.names);
        let mut found = names.filter(|(_, other)| *other == name);
        found.next().map(|(index, _)| index)
    }

    /// Calls `tell` with every user and status, as if nobody knew anything about them.
    pub fn tell_all(&self, tell: impl Fn(&Arc<str>, Status)) {
        for index in 0..Stripes::<()>::COUNT {
            // What changes after that is told in the right order, because of the lock.
            for (user, record) in &mut self.stripes.at(index).records {
                record.told = record.seen();
                tell(user, self.status(record.told, record.is_hidden_in_redis));
            }
        }
    }

    /// Ends the statuses of all connections at once. Calls `go` with every user who was online.
    pub fn end_all(&self, go: impl Fn(&Arc<str>)) {
        for index in 0..Stripes::<()>::COUNT {
            for (user, record) in &mut self.stripes.at(index).records {
                if record.is_online() {
                    record.contributions.clear();
                    go(user);
                }
            }
        }
    }

    /// Decides whether others may know the status of the user, who need not be online.
    pub fn hide(&self, user: &str, is_hidden: bool) {
        self.change(&Arc::from(user), |record| record.hide(is_hidden));
    }

    /// Remembers what others have decided about a user, if the user has a status here.
    pub fn remember_hidden(&self, user: &str, is_hidden: bool) {
        if let Some(record) = self.stripes.of(user).records.get_mut(user) {
            record.is_hidden_in_redis = is_hidden;
        }
    }

    fn change(&self, user: &Arc<str>, change: impl FnOnce(&mut Record)) {
        if !self.is_enabled() {
            return;
        }
        let mut stripe = self.stripes.of(user);
        let Stripe {
            records,
            agenda,
            offline,
        } = &mut *stripe;
        let record = records.entry(Arc::clone(user)).or_default();
        let was_active = record.is_active();
        change(record);
        if was_active && !record.is_active() {
            record.last_active = Some(unix_seconds());
        }
        record.plan(user, agenda, offline, Instant::now());
        self.clock.wake();
        stripe.forget_some(self.max_remembered);
    }

    /// What the watchers of the user know, and the number of the last message. Whoever gets this
    /// must also get every message about the user with a higher number.
    pub fn told(&self, user: &str) -> (Status, u64) {
        let stripe = self.stripes.of(user);
        let number = self.number.load(SeqCst);
        let told = stripe.records.get(user).map(|record| record.told);
        (self.status(told.unwrap_or_default(), false), number)
    }

    /// What is true about the user now, also if it is hidden.
    pub fn current(&self, user: &str) -> Status {
        let stripe = self.stripes.of(user);
        let Some(record) = stripe.records.get(user) else {
            return self.status(Seen::default(), false);
        };
        self.status(record.current(), record.hidden.is_some())
    }

    fn status(&self, seen: Seen, hidden: bool) -> Status {
        let name = seen.status.map(|index| &*self.names[usize::from(index)]);
        Status {
            status: name.unwrap_or(OFFLINE).to_owned(),
            last_active: seen.last_active,
            hidden,
        }
    }

    /// Ends the statuses of connections that do not come back, and calls `tell` with the user, the
    /// number of the message and the new status. `come_or_go` is called with a user who has come online
    /// or gone offline, also if watchers may not know it, and with whether the user is online. Calls
    /// about one user do not overlap.
    /// `admit` waits while there is too much to tell. The node needs this once.
    pub async fn run<A: Future<Output = ()>>(
        &self,
        tell: impl Fn(&Arc<str>, u64, Status),
        come_or_go: impl Fn(&Arc<str>, bool),
        admit: impl Fn() -> A,
    ) {
        let next_in = |index| self.stripes.at(index).agenda.next();
        let visit = |index, now| self.visit(index, now, &tell, &come_or_go);
        self.clock.run(next_in, visit, admit).await;
    }

    fn visit(
        &self,
        index: usize,
        now: Instant,
        tell: impl Fn(&Arc<str>, u64, Status),
        come_or_go: impl Fn(&Arc<str>, bool),
    ) {
        let mut stripe = self.stripes.at(index);
        while let Some((chore, user)) = stripe.agenda.take_due(now) {
            let Stripe {
                records,
                agenda,
                offline,
            } = &mut *stripe;
            let Some(record) = records.get_mut(&user) else {
                continue;
            };
            match chore {
                Chore::Tell => {
                    record.is_planned = false;
                    let seen = record.seen();
                    if seen != record.told {
                        record.told = seen;
                        let number = self.number.fetch_add(1, SeqCst) + 1;
                        tell(&user, number, self.status(seen, record.is_hidden_in_redis));
                    }
                    if record.is_online() != record.was_online {
                        record.was_online = record.is_online();
                        come_or_go(&user, record.was_online);
                    }
                }
                Chore::Leave => {
                    record.is_leaving = false;
                    let is_left = |other: &Contribution| other.until.is_none_or(|time| time > now);
                    record.contributions.retain(is_left);
                    record.plan(&user, agenda, offline, now);
                }
            }
        }
        stripe.forget_some(self.max_remembered);
    }
}

impl Stripe {
    /// Forgets those who have been offline for the longest time, when there are too many.
    fn forget_some(&mut self, max_remembered: usize) {
        while self.offline.len() > max_remembered
            // Watchers have to learn first what has changed.
            && let Some((_, user)) = self.offline.first()
            && self.records.get(user).is_none_or(|record| !record.is_planned)
            && let Some((_, user)) = self.offline.pop_first()
        {
            self.records.remove(&user);
        }
        if self.records.len() < self.records.capacity() / 4 {
            self.records.shrink_to(self.records.len() * 2);
        }
    }
}

impl Record {
    fn contribution(&mut self, connection: Uuid) -> Option<&mut Contribution> {
        let mut contributions = self.contributions.iter_mut();
        contributions.find(|other| other.connection == connection)
    }

    /// The one that comes first in the list wins.
    fn status(&self) -> Option<Index> {
        self.contributions.iter().map(|other| other.status).min()
    }

    fn is_online(&self) -> bool {
        !self.contributions.is_empty()
    }

    /// Whether a connection that has not ended has the first status of the list.
    fn is_active(&self) -> bool {
        let mut contributions = self.contributions.iter();
        contributions.any(|other| other.until.is_none() && other.status == 0)
    }

    fn current(&self) -> Seen {
        let status = self.status();
        Seen {
            status,
            last_active: self.last_active.filter(|_| status != Some(0)),
        }
    }

    /// What others may see now.
    fn seen(&self) -> Seen {
        self.hidden.unwrap_or_else(|| self.current())
    }

    /// Others go on to see somebody who has gone offline at the moment of hiding. Without that
    /// time, they could tell the two apart.
    fn hide(&mut self, is_hidden: bool) {
        if !is_hidden {
            self.hidden = None;
        } else if self.hidden.is_none() {
            self.hidden = Some(Seen {
                status: None,
                last_active: self.is_active().then(unix_seconds).or(self.last_active),
            });
        }
    }

    /// Plans what has to happen after a change. The watchers learn soon about it, if they may.
    fn plan(
        &mut self,
        user: &Arc<str>,
        agenda: &mut Agenda<(Chore, Arc<str>)>,
        offline: &mut BTreeSet<(Instant, Arc<str>)>,
        now: Instant,
    ) {
        let ends = self.contributions.iter().filter_map(|other| other.until);
        if !self.is_leaving
            && let Some(time) = ends.min()
        {
            self.is_leaving = true;
            agenda.add(time, (Chore::Leave, Arc::clone(user)));
        }
        if self.is_online() {
            if let Some(time) = self.offline_since.take() {
                offline.remove(&(time, Arc::clone(user)));
            }
        } else if self.offline_since.is_none() {
            self.contributions.shrink_to_fit();
            self.offline_since = Some(now);
            offline.insert((now, Arc::clone(user)));
        }
        let is_told = self.seen() == self.told && self.is_online() == self.was_online;
        if !self.is_planned && !is_told {
            self.is_planned = true;
            agenda.add(now + WINDOW, (Chore::Tell, Arc::clone(user)));
        }
    }
}

impl Node {
    /// Adds a connection to those that decide the status of its user. `is_hidden` changes whether
    /// others may know the status, if it is there.
    pub async fn enter_status(
        &self,
        user: &Arc<str>,
        connection: Uuid,
        is_hidden: Option<bool>,
    ) -> Result<(), ClientError> {
        let Some(redis) = self.redis.as_ref().filter(|_| self.statuses.is_enabled()) else {
            self.statuses.enter(user, connection, is_hidden, None);
            return Ok(());
        };
        let user_only = std::slice::from_ref(user);
        let elsewhere = match redis.statuses_of(user_only, is_hidden).await {
            Ok(statuses) => statuses.into_iter().next(),
            // The others would see somebody who is to be hidden.
            Err(down) if is_hidden.is_some() => return Err(down.into()),
            Err(_) => None,
        };
        let name = elsewhere.as_ref().map(|status| &*status.status);
        self.statuses.enter(user, connection, None, name);
        if let Some(status) = elsewhere {
            self.statuses.remember_hidden(user, status.hidden);
        }
        Ok(())
    }

    /// What is true about some users, also if it is hidden from others.
    pub async fn statuses(&self, users: &[Arc<str>]) -> Result<Vec<Status>, ClientError> {
        if let Some(redis) = &self.redis {
            return Ok(redis.statuses_of(users, None).await?);
        }
        let statuses = users.iter().map(|user| self.statuses.current(user));
        Ok(statuses.collect())
    }

    /// Decides whether others may know the status of a user, who need not be online.
    pub async fn hide(&self, user: &Arc<str>, is_hidden: bool) -> Result<(), ClientError> {
        match &self.redis {
            Some(redis) => {
                let users = std::slice::from_ref(user);
                redis.statuses_of(users, Some(is_hidden)).await?;
            }
            None => self.statuses.hide(user, is_hidden),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{future::ready, num::NonZeroUsize};

    use tokio::time::sleep;

    use super::{
        super::testing::{self, PATIENCE, id},
        *,
    };
    use crate::random::Random;

    /// Each has the user, the number and the status.
    type Messages = testing::Messages<(String, u64, Status)>;

    /// No name means anything to the server.
    const NAMES: [&str; 3] = ["ready", "busy", "asleep"];
    const DELAY: Duration = Duration::from_secs(10);

    fn start(max_remembered: usize) -> (Arc<Statuses>, Messages) {
        let statuses = Arc::new(Statuses::new(&StatusSettings {
            names: NAMES.map(str::to_owned).to_vec(),
            offline_delay: DELAY,
            max_remembered: NonZeroUsize::new(max_remembered).unwrap(),
            ..StatusSettings::default()
        }));
        let messages = Messages::default();
        let (running, log) = (Arc::clone(&statuses), Arc::clone(&messages));
        tokio::spawn(async move {
            let tell = |user: &Arc<str>, number, status: Status| {
                let message = (user.to_string(), number, status);
                log.lock().unwrap().push(message);
            };
            running.run(tell, |_, _| {}, || ready(())).await;
        });
        (statuses, messages)
    }

    /// The statuses that watchers were told.
    async fn told(messages: &Messages) -> Vec<String> {
        let messages = testing::told(messages).await.into_iter();
        messages.map(|(_, _, status)| status.status).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_status_of_the_list_wins() {
        let (statuses, messages) = start(1000);
        let robot = Arc::from("robot");
        assert_eq!(statuses.current("robot").status, "offline");
        statuses.enter(&robot, id(1), None, None);
        statuses.enter(&robot, id(2), None, None);
        assert_eq!(told(&messages).await, ["ready"]);

        assert!(statuses.set(&robot, id(1), "asleep"));
        assert!(told(&messages).await.is_empty());
        assert!(statuses.set(&robot, id(2), "busy"));
        assert_eq!(told(&messages).await, ["busy"]);
        statuses.leave(&robot, id(2));
        assert!(told(&messages).await.is_empty());
        sleep(DELAY).await;
        assert_eq!(told(&messages).await, ["asleep"]);
        assert!(!statuses.set(&robot, id(1), "online"));
        // There is no such connection.
        assert!(statuses.set(&robot, id(3), "ready"));
        assert!(told(&messages).await.is_empty());
        assert!(statuses.set(&robot, id(1), "ready"));
        assert_eq!(told(&messages).await, ["ready"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_short_absence_is_no_news() {
        let (statuses, messages) = start(1000);
        let ann = Arc::from("ann");
        statuses.enter(&ann, id(1), None, None);
        assert_eq!(told(&messages).await, ["ready"]);
        assert_eq!(statuses.current("ann").last_active, None);
        for number in 1..5 {
            statuses.leave(&ann, id(number));
            sleep(DELAY - PATIENCE).await;
            assert_eq!(statuses.current("ann").status, "ready");
            statuses.enter(&ann, id(number + 1), None, None);
            sleep(Duration::from_secs(5)).await;
        }
        assert!(told(&messages).await.is_empty());

        // The new connection of somebody who was busy does not say that they are ready.
        statuses.set(&ann, id(5), "busy");
        assert_eq!(told(&messages).await, ["busy"]);
        let last_active = statuses.current("ann").last_active;
        statuses.leave(&ann, id(5));
        statuses.enter(&ann, id(6), None, None);
        statuses.enter(&ann, id(7), None, None);
        statuses.leave(&ann, id(6));
        assert!(told(&messages).await.is_empty());
        assert_eq!(statuses.current("ann").last_active, last_active);
        statuses.set(&ann, id(7), "ready");
        assert_eq!(told(&messages).await, ["ready"]);

        let before = unix_seconds();
        statuses.leave(&ann, id(7));
        sleep(DELAY - PATIENCE).await;
        assert!(messages.lock().unwrap().is_empty());
        assert_eq!(told(&messages).await, ["offline"]);
        let last_active = statuses.current("ann").last_active.unwrap();
        assert!((before..=unix_seconds()).contains(&last_active));
        assert_eq!(statuses.told("ann").0.last_active, Some(last_active));
    }

    #[tokio::test(start_paused = true)]
    async fn others_do_not_notice_which_connections_come_back() {
        let (statuses, messages) = start(1000);
        let ann = Arc::from("ann");
        let (phone, laptop) = (id(1), id(2));
        statuses.enter(&ann, phone, None, None);
        statuses.enter(&ann, laptop, None, None);
        statuses.set(&ann, laptop, "asleep");
        assert_eq!(told(&messages).await, ["ready"]);

        // Others see what comes first in the list, whichever of them comes back.
        statuses.leave(&ann, phone);
        sleep(DELAY / 2).await;
        statuses.enter(&ann, id(3), None, None);
        statuses.leave(&ann, laptop);
        sleep(DELAY / 2).await;
        statuses.enter(&ann, id(4), None, None);
        statuses.leave(&ann, id(3));
        statuses.leave(&ann, id(4));
        sleep(DELAY / 2).await;
        let before = unix_seconds();
        statuses.enter(&ann, id(5), None, None);
        statuses.enter(&ann, id(6), None, None);
        assert!(statuses.stripes.sum(|stripe| stripe.agenda.len()) <= 1);
        sleep(DELAY * 2).await;
        assert!(told(&messages).await.is_empty());

        // The phone goes for good, and soon after that the laptop is gone only for a moment. It
        // does not take over the status of the phone.
        statuses.leave(&ann, id(6));
        sleep(DELAY / 2).await;
        statuses.leave(&ann, id(5));
        statuses.enter(&ann, id(5), None, None);
        sleep(DELAY / 2 - PATIENCE).await;
        assert_eq!(statuses.current("ann").status, "ready");
        assert_eq!(told(&messages).await, ["asleep"]);
        let last_active = statuses.current("ann").last_active;
        assert!(last_active >= Some(before));
        // Another device that comes later does not change it.
        statuses.enter(&ann, id(7), None, None);
        statuses.leave(&ann, id(5));
        statuses.leave(&ann, id(7));
        assert!(told(&messages).await.is_empty());
        sleep(DELAY).await;
        assert_eq!(told(&messages).await, ["offline"]);
        assert_eq!(statuses.told("ann").0.last_active, last_active);
        assert_eq!(statuses.stripes.sum(|stripe| stripe.agenda.len()), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn others_do_not_notice_that_devices_come_back_and_say_their_status() {
        const TICK: Duration = Duration::from_millis(500);
        let (statuses, messages) = start(1000);
        let mut random = Random(3);
        for round in 0..10 {
            let user = Arc::from(format!("user{round}"));
            // Each has its connection, and the ticks until it comes back.
            let mut devices = NAMES.map(|_| (Uuid::nil(), 1));
            for _ in 0..100 {
                for ((connection, absence), status) in devices.iter_mut().zip(NAMES) {
                    if *absence > 0 {
                        *absence -= 1;
                        if *absence == 0 {
                            *connection = Uuid::new_v4();
                            statuses.enter(&user, *connection, None, None);
                            statuses.set(&user, *connection, status);
                        }
                    } else if random.below(5) == 0 {
                        statuses.leave(&user, *connection);
                        *absence = 1 + random.below(18);
                    }
                }
                sleep(TICK).await;
            }
            let mut news = testing::told(&messages).await;
            // The devices of the last round may not have come back.
            news.retain(|(other, _, _)| **other == *user);
            assert_eq!(news.len(), 1, "{news:?}");
        }
        sleep(DELAY).await;
        told(&messages).await;

        // What a client says is true at once if it has not reconnected, or did so long ago.
        for user in ["ann", "bob"].map(Arc::from) {
            statuses.enter(&user, id(0), None, None);
            if *user == *"bob" {
                statuses.leave(&user, id(0));
                statuses.enter(&user, id(0), None, None);
            }
            statuses.enter(&user, id(1), None, None);
            statuses.set(&user, id(1), "busy");
            assert_eq!(told(&messages).await, ["ready"]);
            sleep(DELAY).await;
            statuses.leave(&user, id(1));
            statuses.set(&user, id(0), "busy");
            assert_eq!(told(&messages).await, ["busy"]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn combines_changes_within_a_moment() {
        let (statuses, messages) = start(1000);
        let ann = Arc::from("ann");
        statuses.enter(&ann, id(1), None, None);
        statuses.set(&ann, id(1), "asleep");
        statuses.set(&ann, id(1), "busy");
        assert_eq!(told(&messages).await, ["busy"]);
        statuses.set(&ann, id(1), "asleep");
        statuses.set(&ann, id(1), "busy");
        assert!(told(&messages).await.is_empty());

        // Somebody who never stops changing causes one message for each window.
        for number in 0..100 {
            statuses.set(&ann, id(1), NAMES[number / 3 % 3]);
            sleep(WINDOW / 10).await;
        }
        assert!((5..=11).contains(&told(&messages).await.len()));
    }

    #[tokio::test(start_paused = true)]
    async fn nobody_sees_who_is_hidden() {
        let (statuses, messages) = start(1000);
        let ann = Arc::from("ann");
        statuses.enter(&ann, id(1), Some(true), None);
        assert!(told(&messages).await.is_empty());
        assert_eq!(statuses.told("ann").0.status, "offline");
        let expected = Status {
            status: "ready".to_owned(),
            last_active: None,
            hidden: true,
        };
        assert_eq!(statuses.current("ann"), expected);

        // Neither saying it again nor a connection that says nothing about it reveals the user.
        statuses.hide("ann", true);
        statuses.enter(&ann, id(2), None, None);
        assert!(told(&messages).await.is_empty());
        statuses.hide("ann", false);
        assert_eq!(told(&messages).await, ["ready"]);
        statuses.set(&ann, id(1), "busy");
        statuses.set(&ann, id(2), "busy");
        assert_eq!(told(&messages).await, ["busy"]);
        let last_active = statuses.told("ann").0.last_active;
        assert!(last_active.is_some());

        // It looks as if the user had gone, whatever happens then.
        statuses.hide("ann", true);
        assert_eq!(told(&messages).await, ["offline"]);
        assert_eq!(statuses.told("ann").0.last_active, last_active);
        statuses.set(&ann, id(1), "ready");
        statuses.hide("ann", true);
        assert!(told(&messages).await.is_empty());
        statuses.hide("ann", false);
        assert_eq!(told(&messages).await, ["ready"]);
        let before = unix_seconds();
        statuses.hide("ann", true);
        assert_eq!(told(&messages).await, ["offline"]);
        assert!(statuses.told("ann").0.last_active >= Some(before));

        // It can be decided before the user comes.
        statuses.hide("bob", false);
        assert_eq!(statuses.current("bob").last_active, None);
        statuses.hide("bob", true);
        statuses.enter(&Arc::from("bob"), id(3), None, None);
        assert!(told(&messages).await.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn remembers_only_some_who_are_offline() {
        const MAX: usize = Stripes::<()>::COUNT * 2;
        let (statuses, messages) = start(MAX);
        let users: Vec<Arc<str>> = (0..10 * MAX).map(|n| n.to_string().into()).collect();
        for (number, user) in users.iter().enumerate() {
            statuses.enter(user, id(number), None, None);
        }
        assert_eq!(told(&messages).await.len(), users.len());
        let count = |statuses: &Statuses| statuses.stripes.sum(|stripe| stripe.records.len());
        assert_eq!(count(&statuses) as usize, users.len());
        for (number, user) in users.iter().enumerate() {
            statuses.leave(user, id(number));
        }
        sleep(DELAY).await;
        // Everybody who watches learns it, also about those who are forgotten.
        assert_eq!(told(&messages).await, vec!["offline"; users.len()]);
        sleep(Duration::from_secs(1)).await;
        assert_eq!(count(&statuses) as usize, MAX);
        for user in &users {
            statuses.hide(user, true);
        }
        told(&messages).await;
        assert_eq!(count(&statuses) as usize, MAX);
        let left = |stripe: &Stripe| stripe.agenda.len() + stripe.offline.len();
        assert_eq!(statuses.stripes.sum(left) as usize, MAX);

        // Somebody who comes back is not forgotten.
        let mut users = users.iter();
        let back = users.find(|user| statuses.current(user).hidden).unwrap();
        statuses.enter(back, id(0), None, None);
        told(&messages).await;
        assert_eq!(statuses.stripes.sum(left) as usize, MAX - 1);
        // That lasts until the user goes again.
        statuses.leave(back, id(0));
        sleep(DELAY).await;
        told(&messages).await;
        assert_eq!(statuses.stripes.sum(left) as usize, MAX);
    }

    #[tokio::test(start_paused = true)]
    async fn watchers_know_the_status_whenever_they_came() {
        let (statuses, messages) = start(1000);
        let ann = Arc::from("ann");
        let mut random = Random(7);
        let mut watchers = Vec::new();
        let mut connected = [false; 3];
        for _ in 0..1000 {
            let number = random.below(3);
            let is_connected = &mut connected[number];
            let connection = id(number);
            if !*is_connected {
                statuses.enter(&ann, connection, None, None);
                *is_connected = true;
            } else if random.below(3) == 0 {
                statuses.leave(&ann, connection);
                *is_connected = false;
            } else {
                assert!(statuses.set(&ann, connection, NAMES[random.below(3)]));
            }
            if random.below(10) == 0 {
                watchers.push(statuses.told("ann"));
            }
            let is_long = random.below(20) == 0;
            let pause = if is_long {
                15_000
            } else {
                random.below(150) as u64
            };
            sleep(Duration::from_millis(pause)).await;
        }
        sleep(DELAY + WINDOW + 2 * PATIENCE).await;
        let messages = messages.lock().unwrap();
        for (first, since) in watchers {
            let mut later = messages.iter().filter(|(_, number, _)| *number > since);
            let last = later.next_back().map_or(&first, |(_, _, status)| status);
            assert_eq!(*last, statuses.current("ann"));
        }
    }
}
