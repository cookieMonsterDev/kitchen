//! Shares messages, history, presence, activity and statuses with other nodes through Redis or
//! Valkey.
//!
//! Each node knows in its own memory what is true about its clients. One task for each kind of
//! knowledge writes what has changed to Redis, which keeps a part for each node. Whoever needs the
//! whole puts the parts together. When the connection fails, a [`Session`] ends as a whole. In the next
//! one the node is a new one and writes everything again, and the parts of the former one are removed
//! like those of a node that is gone.

mod activity;
mod events;
mod keys;
mod link;
mod listening;
mod messages;
mod nodes;
mod notes;
mod outdated;
mod presence;
mod queue;
mod scripts;
mod status;
mod streams;
mod topics;

use std::{
    convert::Infallible,
    future::pending,
    sync::{Arc, atomic::AtomicU64},
    time::Duration,
};

use tokio::{
    select,
    sync::mpsc,
    time::{Instant, sleep, sleep_until},
    try_join,
};
use tracing::{info, warn};

use super::{
    Counter, Node,
    activity::{Activities, Doings},
    status::Status,
};
use crate::{
    codes::ClientError,
    config::{RedisSettings, StatusSettings},
    outgoing::vary,
};
use keys::Topic;
use link::{Connected, Link, Session, io_cause};
use notes::{Inquiries, MAX_INQUIRIES};
pub use outdated::Outdated;
use presence::Place;
pub use presence::Present;
use queue::Queue;
use scripts::LEAVE as LEAVE_NODE;
use streams::millis;
use topics::Topics;

/// Calls that go to Redis together.
const MAX_BATCH: usize = 500;

/// Time before the next attempt to connect.
const MIN_BACKOFF: Duration = Duration::from_millis(50);
const MAX_BACKOFF: Duration = Duration::from_secs(5);

/// How long an interruption can last before what clients do on other nodes counts as over.
const MAX_ACTIVITY_AGE: Duration = Duration::from_secs(15);

/// There is no connection to Redis, or it did not do what it should.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Down;

impl From<Down> for ClientError {
    fn from(Down: Down) -> Self {
        Self::INTERNAL
    }
}

pub struct Redis {
    link: Link,
    pub interruptions: Counter,
    /// The statuses in their order, as JSON for the scripts.
    status_names: String,
    topics: Topics,
    /// What clients of all nodes do in the channels with followers on this one.
    pub view: Activities,
    /// The number of the last message about a status.
    status_number: AtomicU64,
    /// The clients that have entered or left the presence of a channel on this node.
    pub presence: Outdated<Place, Option<Present>>,
    /// What clients of this node have begun, changed or ended.
    pub activities: Arc<Doings>,
    /// The statuses that users have on this node.
    pub statuses: Outdated<Arc<str>, Status>,
    /// Whether the backend learns who is online.
    status_webhooks: bool,
    /// Channels that may have got their first subscriber on this node, or lost the last one, if the
    /// backend learns that.
    occupied: Outdated<Arc<str>, ()>,
    inquiries: Inquiries,
}

impl Redis {
    pub fn new(settings: &RedisSettings, statuses: &StatusSettings) -> Self {
        Self {
            link: Link::new(settings.client.clone(), settings.prefix.clone()),
            interruptions: Counter::default(),
            status_names: serde_json::to_string(&statuses.names).expect("texts can be JSON"),
            topics: Topics::default(),
            view: Activities::default(),
            status_number: AtomicU64::default(),
            presence: Outdated::default(),
            activities: Arc::default(),
            statuses: Outdated::default(),
            status_webhooks: statuses.webhooks,
            occupied: Outdated::default(),
            inquiries: Inquiries::default(),
        }
    }

    pub fn is_up(&self) -> bool {
        self.link.session().is_ok()
    }

    /// Waits until there is a connection.
    pub async fn up(&self) {
        self.link.up().await;
    }

    /// Keeps the connection to Redis, and does everything that needs it. The node needs this once.
    pub async fn run(&self, node: &Node) {
        let mut backoff = MIN_BACKOFF;
        let mut lost_at = None;
        loop {
            let connected = select! {
                connected = self.connect(node, &mut backoff) => connected,
                never = self.forget_others(lost_at) => match never {},
            };
            info!("connected to Redis");
            let started_at = Instant::now();
            let session = connected.session.clone();
            self.begin(node, &session);
            // A node that has just started has missed all of them, but usually nobody is there yet.
            if connected.has_missed_orders && node.connections() > 0 {
                warn!(
                    "the backend has used a method such as disconnect or unsubscribe while this node \
                     was without Redis, so all clients connect again, and what they may do is checked"
                );
                node.send_clients_away();
            }
            select! {
                () = session.ended() => {}
                Err(Down) = self.work(node, connected) => session.end(),
            }
            self.link.set_session(None);
            self.close();
            self.interruptions.add(1);
            warn!("the connection to Redis is interrupted");
            if started_at.elapsed() > MAX_BACKOFF {
                backoff = MIN_BACKOFF;
                lost_at = None;
            }
            // Not again after a session that was too short to learn everything.
            lost_at.get_or_insert_with(Instant::now);
        }
    }

    /// Tries it again and again. After a session that ended soon, it waits longer.
    async fn connect(&self, node: &Node, backoff: &mut Duration) -> Connected {
        let own = [Topic::Node(node.id), Topic::EveryNode];
        loop {
            sleep(vary(*backoff)).await;
            *backoff = (*backoff * 2).min(MAX_BACKOFF);
            match self.link.connect(&own).await {
                Ok(connected) => return connected,
                Err(error) => {
                    let (kind, cause) = (error.kind(), io_cause(&error));
                    warn!(?kind, code = error.code(), cause, "cannot reach Redis")
                }
            }
        }
    }

    /// Ends what clients do as far as followers know, when nobody can tell any more who stops.
    async fn forget_others(&self, lost_at: Option<Instant>) -> Infallible {
        if let Some(lost_at) = lost_at {
            sleep_until(lost_at + MAX_ACTIVITY_AGE).await;
            self.view.end_all();
        }
        pending().await
    }

    /// Begins to collect what changes on this node.
    fn collect(&self) {
        self.topics.outdated.open();
        self.topics.doubtful.open();
        self.presence.open();
        self.activities.open();
        self.statuses.open();
        self.occupied.open();
    }

    /// Forgets what has changed on this node, because everything is written in the next session.
    fn close(&self) {
        self.topics.close();
        self.presence.close();
        self.activities.close();
        self.statuses.close();
        self.occupied.close();
    }

    /// Waits until Redis knows everything that has changed on this node before.
    async fn written(&self) -> Result<(), Down> {
        try_join!(
            self.presence.written(),
            self.activities.written(),
            self.statuses.written(),
            self.occupied.written(),
        )?;
        Ok(())
    }

    /// Writes everything that is true on this node, because Redis knows nothing about it in a new
    /// session. What changes from now on is written after that.
    fn begin(&self, node: &Node, session: &Session) {
        self.collect();
        self.link.set_session(Some(session.clone()));
        self.topics.check_all();
        for channel in node.channels.names() {
            self.topics.check(Topic::Channel(&channel));
            node.check_occupied(&channel);
        }
        for user in node.watched.names() {
            self.topics.check(Topic::User(&user));
        }
        node.memory.for_each_present(|channel, client, announces| {
            let place = (channel.into(), client.client.as_str().into());
            let present = Present {
                client,
                announces,
                returns: true,
            };
            self.presence.add(place, Some(present));
        });
        node.activities.tell_all();
        node.statuses
            .tell_all(|user, status| self.statuses.add(Arc::clone(user), status));
    }

    /// Returns only when the session is over.
    async fn work(
        &self,
        node: &Node,
        Connected {
            session,
            subscriber,
            stream,
            has_missed_orders: _,
        }: Connected,
    ) -> Result<Infallible, Down> {
        let session = &session;
        let (queue, messages) = Queue::new();
        let (asked, inquiries) = mpsc::channel(MAX_INQUIRIES);
        try_join!(
            queue.fill(stream),
            self.handle(node, session, &queue, messages, asked),
            self.answer_all(node, session, inquiries),
            self.listen(node, session, subscriber),
            self.write_presence(session),
            self.write_activities(session),
            self.write_statuses(session),
            self.write_occupied(node, session),
            self.beat(node, session),
            self.clear_up_others(session),
            self.leave_former_nodes(session),
            self.tell_gaps(node),
            self.look_again(node, session),
            self.keep_positions(node, session),
        )?;
        pending().await
    }

    /// Lets others clear up after the former session, once everything is written again.
    async fn leave_former_nodes(&self, session: &Session) -> Result<(), Down> {
        self.written().await?;
        self.link.leave_former_nodes(session).await
    }

    /// Says what has changed last on this node, and that others have to clear up after it. They do
    /// that after `delay`, because its clients come back on other nodes.
    pub async fn leave(&self, delay: Duration) -> Result<(), Down> {
        let session = self.link.session()?;
        self.written().await?;
        let mut call = LEAVE_NODE.call(&[&session.keys.prefix]);
        session
            .run(call.arg(&session.keys.node).arg(millis(delay)))
            .await
    }
}
