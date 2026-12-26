//! What the backend learns through webhooks, when several nodes know something about it.

use std::{sync::Arc, time::Duration};

use jiff::Timestamp;

use super::{
    Down, Redis,
    link::Session,
    millis,
    scripts::{GIVE_BACK, OCCUPY, TAKE_EVENTS},
};
use crate::node::{
    Node,
    events::{Event, MAX_EVENTS, PAUSE, Subject},
};

/// How long the events of a node that sends them wait for it. It must be longer than a request.
const LEASE: Duration = Duration::from_mins(1);

impl Subject {
    /// The name of the thing in the scripts.
    fn thing(&self) -> String {
        match self {
            Self::Channel(channel) => format!("o:{channel}"),
            Self::User(user) => format!("s:{user}"),
        }
    }

    fn of(thing: &str) -> Option<Self> {
        Some(match thing.split_once(':')? {
            ("o", channel) => Self::Channel(channel.into()),
            ("s", user) => Self::User(user.into()),
            _ => return None,
        })
    }
}

impl Redis {
    /// Tells the others which channels have subscribers on this node.
    pub async fn write_occupied(&self, node: &Node, session: &Session) -> Result<(), Down> {
        let keys = &session.keys;
        let write = |(channel, ()): &(Arc<str>, ())| {
            let namespace = node.namespace(channel).ok();
            let namespace = namespace.filter(|_| node.channels.contains(channel));
            let mut call = OCCUPY.call(&[&keys.prefix]);
            call.arg(&**channel)
                .arg(&keys.node)
                .arg(namespace.map(|namespace| millis(namespace.empty_delay)));
            call
        };
        loop {
            let batch = self.occupied.take().await;
            session.run_each(batch.entries.iter().map(write)).await?;
            batch.finish();
        }
    }

    /// Takes events for one request to the backend. If they are not given back, another node sends
    /// them after some time.
    pub async fn take_events(&self) -> Result<Vec<Event>, Down> {
        let session = self.link.session()?;
        let mut call = TAKE_EVENTS.call(&[&session.keys.prefix]);
        call.arg(MAX_EVENTS).arg(millis(LEASE)).arg(millis(PAUSE));
        let (time, found): (i64, Vec<(String, bool, String)>) = session.run(&call).await?;
        let timestamp = Timestamp::from_millisecond(time).unwrap_or_default();
        let events = found.into_iter().filter_map(|(thing, is_there, last)| {
            Some(Event {
                subject: Subject::of(&thing)?,
                is_there,
                timestamp,
                last_active: last.parse().ok(),
            })
        });
        Ok(events.collect())
    }

    /// Ends what [`Self::take_events`] started, with everything that it returned. If nobody knows
    /// whether the backend has it, it is sent again after `delay`.
    pub async fn give_events_back(
        &self,
        events: &[Event],
        are_told: bool,
        delay: Duration,
    ) -> Result<(), Down> {
        let session = self.link.session()?;
        let Some(first) = events.first() else {
            return Ok(());
        };
        let taken_until = first.timestamp.as_millisecond() + millis(LEASE) as i64;
        let mut call = GIVE_BACK.call(&[&session.keys.prefix]);
        call.arg(are_told).arg(millis(delay)).arg(taken_until);
        for event in events {
            call.arg(event.subject.thing()).arg(event.is_there);
        }
        session.run(&call).await
    }

    /// Says that a channel may have got its first subscriber on this node, or lost the last one.
    pub fn check_occupied(&self, channel: &str) {
        self.occupied.add(channel.into(), ());
    }
}
