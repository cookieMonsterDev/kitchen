//! The channels and users whose messages this node gets from Redis, because it has subscribers or
//! watchers for them, and how far it has got with each.

use std::{collections::HashMap, mem, sync::Arc, time::Duration};

use tokio::{sync::oneshot, time::timeout};

use super::{Down, keys::Topic, outdated::Outdated, status::Seen};
use crate::{
    node::{Recovery, stripes::Stripes},
    protocol::{Publication, StreamPosition},
};

/// Time for a topic to open. It takes long only when Redis does not answer.
const OPEN_TIMEOUT: Duration = Duration::from_secs(5);

/// By the text of the [`Topic`].
#[derive(Default)]
pub struct Topics {
    table: Stripes<HashMap<Arc<str>, Entry>>,
    /// Those that this node may have to begin or to stop listening to.
    pub outdated: Outdated<Arc<str>, ()>,
    /// Users who seem to have gone offline while nobody could tell.
    pub doubtful: Outdated<Arc<str>, ()>,
}

#[derive(Default)]
struct Entry {
    /// Whether Redis sends the messages in this session.
    is_subscribed: bool,
    /// Whether publications with a position, activity and statuses are passed on. Before that, nobody
    /// on this node knows where the topic is, so nobody needs them.
    is_open: bool,
    /// Whether messages may be missing since the connection was interrupted.
    has_gap: bool,
    /// The last message that was passed on, for a channel with a history.
    last: Option<StreamPosition>,
    /// What watchers know, for a user.
    seen: Seen,
    /// Those who wait until it is open.
    waiting: Vec<oneshot::Sender<()>>,
}

impl Topics {
    /// Says that this node may have to begin or to stop listening. The caller has changed before
    /// whether somebody here needs the topic.
    pub fn check(&self, topic: Topic<'_>) {
        self.outdated.add(topic.to_string().into(), ());
    }

    /// Does that with every topic that was needed so far.
    pub fn check_all(&self) {
        for index in 0..Stripes::<()>::COUNT {
            for name in self.table.at(index).keys() {
                self.outdated.add(Arc::clone(name), ());
            }
        }
    }

    /// Waits until the messages of the topic reach those who need them here.
    pub async fn opened(&self, topic: Topic<'_>) -> Result<(), Down> {
        let name = topic.to_string();
        let opened = {
            let mut stripe = self.table.of(&name);
            if !self.outdated.is_open() {
                return Err(Down);
            }
            let name = Arc::from(name.as_str());
            let entry = stripe.entry(Arc::clone(&name)).or_default();
            if entry.is_open {
                return Ok(());
            }
            let (sender, opened) = oneshot::channel();
            // Some may have waited for too long.
            entry.waiting.retain(|other| !other.is_closed());
            entry.waiting.push(sender);
            self.outdated.add(name, ());
            opened
        };
        let result = timeout(OPEN_TIMEOUT, opened).await;
        result.map_err(|_| Down)?.map_err(|_| Down)
    }

    /// Sorts topics that were [checked](Self::check) into those that this node has to begin and to
    /// stop listening to. `is_needed` says whether somebody here needs one, and `forget` is called
    /// for those that nobody needs.
    pub fn sort(
        &self,
        names: impl IntoIterator<Item = Arc<str>>,
        is_needed: impl Fn(&str) -> bool,
        forget: impl Fn(&str),
    ) -> (Vec<Arc<str>>, Vec<Arc<str>>) {
        let (mut added, mut removed) = (Vec::new(), Vec::new());
        for name in names {
            // Under the lock, so that whoever comes now waits until the topic opens again.
            let mut stripe = self.table.of(&name);
            if is_needed(&name) {
                let entry = stripe.entry(Arc::clone(&name)).or_default();
                // One that did not open is tried again.
                if !mem::replace(&mut entry.is_subscribed, true) || !entry.is_open {
                    added.push(name);
                }
            } else if let Some(entry) = stripe.remove(&name) {
                forget(&name);
                if entry.is_subscribed {
                    removed.push(name);
                }
            }
        }
        (added, removed)
    }

    /// Calls `then` if the topic is open.
    pub fn if_open(&self, topic: Topic<'_>, then: impl FnOnce()) {
        let name = topic.to_string();
        let stripe = self.table.of(&name);
        if stripe.get(&*name).is_some_and(|entry| entry.is_open) {
            then();
        }
    }

    /// Opens the topic after `prepare`.
    pub fn open(&self, topic: Topic<'_>, prepare: impl FnOnce()) {
        let name = topic.to_string();
        let mut stripe = self.table.of(&name);
        if let Some(entry) = stripe.get_mut(&*name) {
            prepare();
            entry.open();
        }
    }

    /// Lets nobody wait for the topic any more, because it cannot be opened now. Returns whether
    /// others were getting its messages before the connection was interrupted.
    pub fn refuse(&self, topic: Topic<'_>) -> bool {
        let name = topic.to_string();
        let mut stripe = self.table.of(&name);
        stripe.get_mut(&*name).is_some_and(|entry| {
            entry.waiting = Vec::new();
            entry.has_gap
        })
    }

    /// Passes a publication from the history on with `send`, if it is the next one. Returns the last
    /// position when others between that and this one are missing.
    pub fn receive(
        &self,
        channel: &str,
        position: &StreamPosition,
        send: impl FnOnce(),
    ) -> Option<StreamPosition> {
        let name = Topic::Channel(channel).to_string();
        let mut stripe = self.table.of(&name);
        // Without a last one, nobody needs it.
        let last = stripe.get_mut(&*name)?.last.as_mut()?;
        if last.epoch != position.epoch || position.offset > last.offset + 1 {
            return Some(last.clone());
        }
        if position.offset > last.offset {
            last.offset = position.offset;
            send();
        }
        None
    }

    /// Where the channel was when the last message was passed on.
    pub fn last(&self, channel: &str) -> Option<StreamPosition> {
        let name = Topic::Channel(channel).to_string();
        self.table.of(&name).get(&*name)?.last.clone()
    }

    /// Passes on with `send` what a look at the history after `since` has found, and opens the
    /// channel. Calls `lose` if messages are missing for ever.
    pub fn repair(
        &self,
        channel: &str,
        since: Option<&StreamPosition>,
        found: Recovery,
        mut send: impl FnMut(Publication, StreamPosition),
        lose: impl FnOnce(),
    ) {
        let name = Topic::Channel(channel).to_string();
        let mut stripe = self.table.of(&name);
        let Some(entry) = stripe.get_mut(&*name) else {
            return;
        };
        let Recovery {
            position,
            publications,
            is_complete,
        } = found;
        match &mut entry.last {
            // Nobody has needed a message so far.
            None => entry.last = Some(position),
            Some(last) if is_complete && last.epoch == position.epoch => {
                // Some of them may have come by themselves in the meantime.
                for publication in publications {
                    if publication.offset == last.offset + 1 {
                        last.offset = publication.offset;
                        send(publication, last.clone());
                    }
                }
            }
            last if last.as_ref() == since => {
                *last = Some(position);
                entry.has_gap = false;
                lose();
            }
            // Others have found out the same.
            Some(_) => {}
        }
        entry.open();
    }

    /// Changes what watchers know about a user, and opens the topic. Calls `send` if there is a
    /// difference for those who watch already. An `offline` that comes first after an interruption is
    /// only [doubtful](Self::doubtful): the node of the user may not have written the status again.
    pub fn see(&self, user: &str, seen: Seen, send: impl FnOnce(&Seen)) {
        let name = Topic::User(user).to_string();
        let mut stripe = self.table.of(&name);
        let Some(entry) = stripe.get_mut(&*name) else {
            return;
        };
        if !entry.is_open && seen.is_offline() && !entry.seen.is_offline() {
            self.doubtful.add(user.into(), ());
        } else if entry.seen != seen {
            send(&seen);
            entry.seen = seen;
        }
        entry.open();
    }

    /// Lets watchers see at once that a user is offline who may no longer be seen, also when that would
    /// only be doubtful.
    pub fn hide(&self, user: &str, send: impl FnOnce(&Seen)) {
        let name = Topic::User(user).to_string();
        let mut stripe = self.table.of(&name);
        if let Some(entry) = stripe.get_mut(&*name)
            && !entry.seen.is_offline()
        {
            entry.seen = Seen::default();
            send(&entry.seen);
        }
    }

    /// What watchers know about a user. `number` is called when nothing can change it.
    pub fn seen<T>(&self, user: &str, number: impl FnOnce() -> T) -> (Seen, T) {
        let name = Topic::User(user).to_string();
        let stripe = self.table.of(&name);
        let seen = stripe.get(&*name).map(|entry| entry.seen.clone());
        (seen.unwrap_or_default(), number())
    }

    /// Whether messages of the topic may be missing for ever.
    pub fn has_gap(&self, topic: Topic<'_>) -> bool {
        let name = topic.to_string();
        let stripe = self.table.of(&name);
        stripe.get(&*name).is_some_and(|entry| entry.has_gap)
    }

    /// Says that the subscribers learn about the gap now. Returns whether they did not know yet.
    pub fn forget_gap(&self, topic: Topic<'_>) -> bool {
        let name = topic.to_string();
        let mut stripe = self.table.of(&name);
        let entry = stripe.get_mut(&*name);
        entry.is_some_and(|entry| mem::take(&mut entry.has_gap))
    }

    /// Stops to pass on messages. The next session begins to listen again.
    pub fn close(&self) {
        self.outdated.close();
        self.doubtful.close();
        for index in 0..Stripes::<()>::COUNT {
            for entry in self.table.at(index).values_mut() {
                entry.has_gap |= entry.is_open;
                entry.is_open = false;
                entry.is_subscribed = false;
                entry.waiting = Vec::new();
            }
        }
    }
}

impl Entry {
    fn open(&mut self) {
        self.is_open = true;
        for sender in mem::take(&mut self.waiting) {
            let _ = sender.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use futures_util::{FutureExt, poll};

    use super::*;

    const NEWS: Topic<'_> = Topic::Channel("news");

    fn at(offset: u64) -> StreamPosition {
        StreamPosition {
            offset,
            epoch: "a".to_owned(),
        }
    }

    fn recovery(position: StreamPosition, offsets: &[u64], is_complete: bool) -> Recovery {
        let publications = offsets.iter().map(|offset| Publication {
            offset: *offset,
            ..Publication::default()
        });
        Recovery {
            position,
            publications: publications.collect(),
            is_complete,
        }
    }

    /// What the subscribers of the channel got: offsets, or `None` for the news that they have
    /// missed something.
    #[derive(Default)]
    struct Subscribers {
        topics: Topics,
        got: Vec<Option<u64>>,
    }

    impl Subscribers {
        /// Subscribers of a channel that is at this position.
        fn at(offset: u64) -> Self {
            let subscribers = Self::default();
            subscribers.listen();
            let found = recovery(at(offset), &[], true);
            subscribers
                .topics
                .repair("news", None, found, |_, _| unreachable!(), || ());
            subscribers
        }

        fn listen(&self) {
            self.topics.outdated.open();
            let names = [NEWS.to_string().into()];
            let (added, removed) = self.topics.sort(names, |_| true, |_| unreachable!());
            assert_eq!((added.len(), removed.len()), (1, 0));
        }

        fn receive(&mut self, position: &StreamPosition) -> Option<StreamPosition> {
            let got = &mut self.got;
            let send = || got.push(Some(position.offset));
            self.topics.receive("news", position, send)
        }

        fn repair(&mut self, since: u64, found: Recovery) {
            let mut lost = false;
            let got = &mut self.got;
            let send = |publication: Publication, position: StreamPosition| {
                assert_eq!(publication.offset, position.offset);
                got.push(Some(position.offset));
            };
            self.topics
                .repair("news", Some(&at(since)), found, send, || lost = true);
            if lost {
                self.got.push(None);
            }
        }
    }

    #[test]
    fn publications_come_once_and_in_order() {
        let mut subscribers = Subscribers::at(3);
        for (offset, gap) in [(3, None), (4, None), (4, None), (7, Some(at(4)))] {
            assert_eq!(subscribers.receive(&at(offset)), gap);
        }
        subscribers.repair(4, recovery(at(8), &[5, 6, 7, 8], true));
        // This one was already among them.
        assert_eq!(subscribers.receive(&at(8)), None);
        assert_eq!(subscribers.receive(&at(9)), None);
        assert_eq!(subscribers.got, [4, 5, 6, 7, 8, 9].map(Some));
    }

    #[test]
    fn subscribers_learn_what_is_lost() {
        let mut subscribers = Subscribers::at(3);
        subscribers.repair(3, recovery(at(500), &[], false));
        assert_eq!(subscribers.receive(&at(501)), None);
        // Somebody else has found out the same later.
        subscribers.repair(3, recovery(at(500), &[], false));
        assert_eq!(subscribers.got, [None, Some(501)]);

        // The history was lost, and offsets start again.
        let other = StreamPosition {
            offset: 1,
            epoch: "b".to_owned(),
        };
        assert_eq!(subscribers.receive(&other), Some(at(501)));
        subscribers.repair(501, recovery(other.clone(), &[1], true));
        assert_eq!(subscribers.got.last(), Some(&None));
        assert_eq!(subscribers.topics.last("news"), Some(other));
    }

    #[tokio::test(start_paused = true)]
    async fn an_interruption_is_repaired_before_messages_come_again() {
        let mut subscribers = Subscribers::at(3);
        subscribers.topics.close();
        assert!(subscribers.topics.has_gap(NEWS));
        // Nobody waits while there is no connection.
        assert!(subscribers.topics.opened(NEWS).now_or_never().is_some());
        subscribers
            .topics
            .if_open(NEWS, || unreachable!("nobody listens"));

        subscribers.listen();
        assert_eq!(subscribers.topics.last("news"), Some(at(3)));
        // Redis takes longer than somebody waits.
        assert!(subscribers.topics.opened(NEWS).await.is_err());
        subscribers.repair(3, recovery(at(5), &[4, 5], true));
        assert_eq!(subscribers.got, [4, 5].map(Some));
        assert!(subscribers.topics.opened(NEWS).await.is_ok());
        // The history does not have everything that can be missing, such as joins.
        assert!(subscribers.topics.forget_gap(NEWS));
        assert!(!subscribers.topics.forget_gap(NEWS));

        subscribers.topics.close();
        subscribers.listen();
        subscribers.repair(5, recovery(at(500), &[], false));
        assert_eq!(subscribers.got.last(), Some(&None));
        assert!(!subscribers.topics.has_gap(NEWS), "they know it already");
    }

    #[tokio::test]
    async fn a_refused_topic_can_have_others_who_need_it() {
        let topics = Topics::default();
        topics.outdated.open();
        let mut opened = Box::pin(topics.opened(NEWS));
        assert!(poll!(&mut opened).is_pending());
        assert!(!topics.refuse(NEWS));
        assert!(opened.await.is_err());

        topics.open(NEWS, || ());
        topics.close();
        assert!(topics.refuse(NEWS));
    }

    #[tokio::test]
    async fn listens_only_to_what_somebody_needs() {
        let subscribers = Subscribers::at(3);
        let sort = |is_needed: bool| {
            let forgotten = Cell::new(0);
            let forget = |_: &str| forgotten.set(forgotten.get() + 1);
            let names = [NEWS.to_string().into()];
            let (added, removed) = subscribers.topics.sort(names, |_| is_needed, forget);
            (added.len(), removed.len(), forgotten.get())
        };
        assert_eq!(sort(true), (0, 0, 0));
        assert_eq!(sort(false), (0, 1, 1));
        assert_eq!(sort(false), (0, 0, 0));
        // Whoever comes now has to wait until it is open again.
        assert_eq!(subscribers.topics.last("news"), None);
        assert!(subscribers.topics.opened(NEWS).now_or_never().is_none());
        assert_eq!(sort(true), (1, 0, 0));
    }

    #[test]
    fn watchers_learn_a_status_once() {
        let topics = Topics::default();
        topics.outdated.open();
        let mut told = Vec::new();
        let mut see = |text: &str| {
            let seen = Seen::read(text.as_bytes());
            topics.see("robot", seen, |seen| told.push(seen.status().status));
        };
        see(" ready");
        topics.sort([Topic::User("robot").to_string().into()], |_| true, |_| ());
        see(" ready");
        see("5 busy");
        see("5 busy");
        assert_eq!(told, ["ready", "busy"]);
        let (seen, number) = topics.seen("robot", || 7);
        assert_eq!((seen, number), (Seen::read(b"5 busy"), 7));
        assert_eq!(topics.seen("nobody", || ()).0, Seen::default());
    }

    #[test]
    fn an_offline_right_after_an_interruption_needs_a_second_look() {
        let topics = Topics::default();
        let listen = || {
            topics.outdated.open();
            topics.doubtful.open();
            topics.sort([Topic::User("robot").to_string().into()], |_| true, |_| ());
        };
        let mut told = Vec::new();
        let mut see = |text: &str| {
            let seen = Seen::read(text.as_bytes());
            topics.see("robot", seen, |seen| told.push(seen.status().status));
        };
        listen();
        see(" ready");
        topics.close();
        listen();
        see("5 ");
        assert_eq!(topics.seen("robot", || ()).0, Seen::read(b" ready"));
        let doubtful = topics.doubtful.take().now_or_never().unwrap();
        assert_eq!(doubtful.entries, [("robot".into(), ())]);
        see("5 ");
        // Later on, nobody doubts it.
        see(" ready");
        see("6 ");
        assert_eq!(told, ["ready", "offline", "ready", "offline"]);
        assert!(topics.doubtful.take().now_or_never().is_none());
    }
}
