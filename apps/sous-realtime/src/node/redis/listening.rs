//! Which channels and users this node gets messages about, and how it catches up with them.

use std::{
    sync::{Arc, atomic::Ordering::SeqCst},
    time::Duration,
};

use tokio::{
    select,
    time::{Instant, MissedTickBehavior, interval, interval_at, sleep},
};
use uuid::Uuid;

use super::{
    Down, MAX_BATCH, Redis,
    keys::Topic,
    link::{Session, Subscriber},
    notes::Note,
    scripts::FOLLOW,
    status,
    streams::{self, millis, recover_call, recovery},
};
use crate::{
    config::Namespace,
    node::{Feed, Loss, Node, Recovery, Status},
    protocol::{Publication, StreamPosition},
};

/// Looks at what channels have missed that go to Redis together. All answers together have to arrive
/// in time, and each can be large.
const MAX_LOOKS: usize = 20;

/// Time in which subscribers learn that they may have missed something. All at once would come back
/// at the same moment.
const TELL_TIME: Duration = Duration::from_secs(10);
const TELL_INTERVAL: Duration = Duration::from_millis(100);

/// Time that nodes have after an interruption to write again which users are online.
const DOUBT_TIME: Duration = Duration::from_secs(10);

/// Time between two looks whether the connection that brings messages still works.
const CHECK_INTERVAL: Duration = Duration::from_secs(5);

/// Time between two looks at the positions of channels with subscribers. Redis forgets others.
const KEEP_INTERVAL: Duration = Duration::from_mins(20);

impl Redis {
    /// Listens to the topics that somebody on this node needs.
    pub async fn listen(
        &self,
        node: &Node,
        session: &Session,
        mut subscriber: Subscriber,
    ) -> Result<(), Down> {
        let keys = &session.keys;
        let is_needed = |name: &str| match Topic::parse(name) {
            Some(Topic::Channel(channel)) => node.channels.contains(channel),
            Some(Topic::User(user)) => node.watched.contains(user),
            _ => false,
        };
        let forget = |name: &str| {
            if let Some(Topic::Channel(channel)) = Topic::parse(name)
                && let Some(Feed::Activity(followed)) = node.feed(channel)
            {
                self.view.forget(followed);
            }
        };
        let mut checks = interval(CHECK_INTERVAL);
        checks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let batch = select! {
                batch = self.topics.outdated.take() => batch,
                _ = checks.tick() => {
                    subscriber.check().await?;
                    continue;
                }
            };
            for entries in batch.entries.chunks(MAX_BATCH) {
                let names = entries.iter().map(|(name, ())| Arc::clone(name));
                let (added, removed) = self.topics.sort(names, is_needed, forget);
                let topics = |names: &[Arc<str>]| -> Vec<_> {
                    names.iter().map(|name| keys.topic_named(name)).collect()
                };
                if !removed.is_empty() {
                    subscriber.unsubscribe(topics(&removed)).await?;
                }
                if added.is_empty() {
                    continue;
                }
                match subscriber.subscribe(topics(&added)).await {
                    Ok(()) => self.open(node, session, &added).await?,
                    Err(Down) => {
                        // Redis can refuse it when its memory is full. New subscribers try it again,
                        // but nobody would notice that others get nothing any more.
                        let topics = added.iter().filter_map(|name| Topic::parse(name));
                        let gaps = topics.filter(|topic| self.topics.refuse(*topic));
                        if gaps.count() > 0 || session.is_over() {
                            return Err(Down);
                        }
                    }
                }
            }
            batch.finish();
        }
    }

    /// Finds out where topics are to which this node now listens, and opens them.
    async fn open(&self, node: &Node, session: &Session, topics: &[Arc<str>]) -> Result<(), Down> {
        let mut channels = Vec::new();
        let mut requests = Vec::new();
        for name in topics {
            match Topic::parse(name) {
                Some(Topic::Channel(channel)) => {
                    if let Some(Feed::Activity(followed)) = node.feed(channel) {
                        requests.push(follow_call(session, followed, node.id));
                    } else if let Some(namespace) = node.history_of(channel) {
                        channels.push((channel, namespace));
                    } else {
                        self.topics.open(Topic::Channel(channel), || ());
                    }
                }
                Some(Topic::User(user)) => {
                    requests.push(status::watch_call(session, user, node.id));
                }
                _ => {}
            }
        }
        // The answers come as messages.
        session.run_each(requests).await?;
        for channels in channels.chunks(MAX_LOOKS) {
            self.open_with_history(node, session, channels).await?;
        }
        Ok(())
    }

    /// Finds out what these channels have missed, and opens them.
    async fn open_with_history(
        &self,
        node: &Node,
        session: &Session,
        channels: &[(&str, &Namespace)],
    ) -> Result<(), Down> {
        let max_bytes = node.config.limits.waiting_bytes.get();
        let last = channels
            .iter()
            .map(|(channel, _)| self.topics.last(channel));
        let last: Vec<_> = last.collect();
        let mut looks = redis::pipe();
        for ((channel, namespace), since) in channels.iter().zip(&last) {
            let since = since.as_ref();
            looks.add_command(recover_call(session, channel, namespace, since, max_bytes));
        }
        let answers = session.answers(&looks).await?;
        for (((channel, _), since), answer) in channels.iter().zip(&last).zip(answers) {
            let found = session.read(answer);
            let found = found.and_then(|found| session.check(recovery(found)));
            match found {
                Ok(found) => self.repair(node, channel, since.as_ref(), found),
                Err(Down) if session.is_over() => return Err(Down),
                Err(Down) => {
                    // The channel is new, and Redis has no memory for it. Clients try it again.
                    let topic = Topic::Channel(channel);
                    self.topics.refuse(topic);
                    self.topics.forget_gap(topic);
                    node.lose(channel, Loss::Everything);
                }
            }
        }
        Ok(())
    }

    /// Passes on what a look at the history after `since` has found.
    pub fn repair(
        &self,
        node: &Node,
        channel: &str,
        since: Option<&StreamPosition>,
        found: Recovery,
    ) {
        let send = |publication: Publication, position| {
            node.broadcast(channel, publication.into(), position);
        };
        self.topics.repair(channel, since, found, send, || {
            node.lose(channel, Loss::Everything)
        });
    }

    /// The channels whose messages from the time without a connection are missing for ever. A history
    /// does not have joins.
    fn gaps(&self, node: &Node) -> Vec<(Arc<str>, Loss)> {
        let channels = node.channels.names().into_iter();
        let gaps = channels.filter_map(|channel| {
            let is_gap =
                node.feed(&channel).is_none() && self.topics.has_gap(Topic::Channel(&channel));
            let loss = match node.history_of(&channel) {
                Some(_) => Loss::Joins,
                None => Loss::Everything,
            };
            is_gap.then_some((channel, loss))
        });
        gaps.collect()
    }

    /// Tells the subscribers of these channels that they may have missed something, unless they have
    /// learned it when the channels were opened again.
    pub async fn tell_gaps(&self, node: &Node) -> Result<(), Down> {
        self.topics.outdated.written().await?;
        let gaps = self.gaps(node);
        let steps = TELL_TIME.as_millis() / TELL_INTERVAL.as_millis();
        for gaps in gaps.chunks(gaps.len().div_ceil(steps as usize).max(1)) {
            for (channel, loss) in gaps {
                if self.topics.forget_gap(Topic::Channel(channel)) {
                    node.lose(channel, *loss);
                }
            }
            sleep(TELL_INTERVAL).await;
        }
        Ok(())
    }

    /// Asks a second time about users who seemed to be offline after an interruption. That answer
    /// counts.
    pub async fn look_again(&self, node: &Node, session: &Session) -> Result<(), Down> {
        sleep(DOUBT_TIME).await;
        loop {
            let batch = self.topics.doubtful.take().await;
            let users = batch.entries.iter();
            let requests = users.map(|(user, ())| status::watch_call(session, user, node.id));
            let requests: Vec<_> = requests.collect();
            session.run_each(requests).await?;
        }
    }

    /// Lets Redis remember where the channels are that have subscribers here.
    pub async fn keep_positions(&self, node: &Node, session: &Session) -> Result<(), Down> {
        let mut ticks = interval_at(Instant::now() + KEEP_INTERVAL, KEEP_INTERVAL);
        loop {
            ticks.tick().await;
            let channels = node.channels.names();
            let commands = channels.iter().filter_map(|channel| {
                let ttl = millis(streams::position_ttl(node.history_of(channel)?));
                let mut command = redis::cmd("PEXPIRE");
                command.arg(session.keys.position(channel)).arg(ttl);
                Some(command)
            });
            let commands: Vec<_> = commands.collect();
            session.run_each(commands).await?;
        }
    }

    /// Waits until the messages of a channel reach this node.
    pub async fn joined(&self, channel: &str) -> Result<(), Down> {
        self.topics.opened(Topic::Channel(channel)).await
    }

    /// Says that this node may no longer need the messages of a channel.
    pub fn left(&self, channel: &str) {
        self.topics.check(Topic::Channel(channel));
    }

    /// Waits until the statuses of a user reach this node. Returns what watchers know now, and the
    /// number of the last message.
    pub async fn watch(&self, user: &str) -> Result<(Status, u64), Down> {
        self.topics.opened(Topic::User(user)).await?;
        let number = || self.status_number.load(SeqCst);
        let (seen, number) = self.topics.seen(user, number);
        Ok((seen.status(), number))
    }

    /// Says that this node may no longer need the statuses of a user.
    pub fn unwatched(&self, user: &str) {
        self.topics.check(Topic::User(user));
    }
}

/// Asks Redis to send this node what goes on in a channel.
fn follow_call(session: &Session, channel: &str, own_id: Uuid) -> redis::Cmd {
    let mut call = FOLLOW.call(&[&session.keys.prefix]);
    let note = Note::Activity {
        channel: channel.to_owned(),
    };
    call.arg(channel)
        .arg(Topic::Node(own_id).to_string())
        .arg(note.start());
    call
}
