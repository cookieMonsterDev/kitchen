use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

use super::{Millis, stream::Stream};

/// Streams, publications and keys that are removed before others get their turn. That takes less
/// than half a millisecond.
const CLEANUP_BATCH: usize = 256;

/// Time between two looks at a channel with subscribers that has nothing but its position.
const SUBSCRIBED_DELAY: Millis = 10 * 60 * 1000;

/// The streams of some channels.
///
/// The cleanup must not look through all of them, because most may be idle for days. So each one is
/// in one of two lists, with the time of the next visit to it. That is when the first of its parts
/// expires, or earlier.
#[derive(Default)]
pub struct Streams {
    by_channel: HashMap<Arc<str>, Entry>,
    agenda: BTreeSet<Visit>,
    /// Those that had only a position when the visit was planned. The visit finds out whether they
    /// have more by now, or subscribers.
    idle: BTreeSet<Visit>,
}

type Visit = (Millis, Arc<str>);

struct Entry {
    stream: Stream,
    /// Its time in the list.
    visit_at: Millis,
}

impl Streams {
    /// Lets `change` do something to the stream of the channel, which it creates if necessary.
    pub fn change<R>(&mut self, channel: &str, change: impl FnOnce(&mut Stream) -> R) -> R {
        let entry = match self.by_channel.get_mut(channel) {
            Some(entry) => entry,
            None => self.by_channel.entry(channel.into()).or_insert(Entry {
                stream: Stream::new(),
                visit_at: Millis::MAX,
            }),
        };
        let result = change(&mut entry.stream);
        let expiry = entry.stream.next_expiry();
        if expiry < entry.visit_at {
            let planned = std::mem::replace(&mut entry.visit_at, expiry);
            self.plan(channel, planned);
        }
        result
    }

    /// Like [`Self::change`], but does nothing if there is no stream. No part of it may expire
    /// earlier afterwards.
    pub fn change_existing<R>(
        &mut self,
        channel: &str,
        change: impl FnOnce(&mut Stream) -> R,
    ) -> Option<R> {
        let entry = self.by_channel.get_mut(channel)?;
        Some(change(&mut entry.stream))
    }

    /// Lets a channel whose last subscriber has left count as idle at once, if nothing but its
    /// position is there. A visit that finds subscribers plans the next one for much later.
    pub fn rest(&mut self, channel: &str) {
        if let Some(entry) = self.by_channel.get_mut(channel)
            && entry.stream.is_idle()
        {
            let expiry = entry.stream.next_expiry();
            let planned = std::mem::replace(&mut entry.visit_at, expiry);
            self.plan(channel, planned);
        }
    }

    /// Puts the channel into the right list, with its new time instead of the one planned before.
    fn plan(&mut self, channel: &str, planned: Millis) {
        if let Some((channel, entry)) = self.by_channel.get_key_value(channel) {
            let planned = (planned, Arc::clone(channel));
            if !self.agenda.remove(&planned) {
                self.idle.remove(&planned);
            }
            let list = if entry.stream.is_idle() {
                &mut self.idle
            } else {
                &mut self.agenda
            };
            list.insert((entry.visit_at, Arc::clone(channel)));
        }
    }

    /// Removes a part of what has expired, and the positions of channels that were idle longest
    /// when there are more than `max_idle`. Returns whether there may be more to do. The position
    /// of a channel for which `has_subscribers` is true stays.
    pub fn clean_up(
        &mut self,
        now: Millis,
        max_idle: usize,
        has_subscribers: impl Fn(&str) -> bool,
    ) -> bool {
        let mut budget = CLEANUP_BATCH;
        while budget > 0 {
            let is_due = |list: &BTreeSet<Visit>| list.first().is_some_and(|(due, _)| *due <= now);
            let list = if is_due(&self.agenda) {
                &mut self.agenda
            } else if is_due(&self.idle) || self.idle.len() > max_idle {
                &mut self.idle
            } else {
                break;
            };
            budget -= 1;
            let Some((due, channel)) = list.pop_first() else {
                break;
            };
            let Some(entry) = self.by_channel.get_mut(&channel) else {
                continue;
            };
            budget -= entry.stream.remove_expired(now, budget);
            let expiry = entry.stream.next_expiry();
            let (list, visit_at) = if !entry.stream.is_idle() {
                (&mut self.agenda, expiry)
            } else if has_subscribers(&channel) {
                (&mut self.agenda, now + SUBSCRIBED_DELAY)
            // One that must go early was not used since the last visit if it expires as planned.
            } else if expiry <= due.max(now) {
                self.by_channel.remove(&channel);
                continue;
            } else {
                (&mut self.idle, expiry)
            };
            entry.visit_at = visit_at;
            list.insert((visit_at, channel));
        }
        if self.by_channel.len() < self.by_channel.capacity() / 4 {
            self.by_channel.shrink_to(self.by_channel.len() * 2);
        }
        budget == 0
    }

    #[cfg(test)]
    pub fn contains(&self, channel: &str) -> bool {
        self.by_channel.contains_key(channel)
    }

    /// The numbers of streams, and of the publications and keys in them.
    #[cfg(test)]
    pub fn size(&self) -> (usize, usize) {
        assert_eq!(self.by_channel.len(), self.agenda.len() + self.idle.len());
        let content = self.by_channel.values().map(|entry| entry.stream.len());
        (self.by_channel.len(), content.sum())
    }
}
