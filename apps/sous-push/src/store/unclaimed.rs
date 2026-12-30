//! Rows that have the lease of this node, but that no part of it may know: the commit got no answer, or
//! the caller was gone before the answer came. Nobody would send them, so the store releases them.

use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use tokio::{sync::Notify, time::Instant};

use super::{Held, rows::DeliveryId};
use crate::{
    locks::lock,
    model::{Lane, MessageId},
};

/// How long the store looks for accepted messages that it does not find. After this time, a
/// transaction without an answer cannot store them anymore.
const SEARCH_TIME: Duration = Duration::from_secs(60);

#[derive(Clone, Default)]
pub struct Unclaimed(Arc<Shared>);

#[derive(Default)]
struct Shared {
    rows: Mutex<Rows>,
    added: Notify,
}

#[derive(Default)]
struct Rows {
    accepted: Vec<(MessageId, Instant)>,
    urgent: Held,
    others: Held,
    campaigns: Held,
}

impl Rows {
    fn taken(&mut self, lane: Lane) -> &mut Held {
        match lane {
            Lane::Urgent => &mut self.urgent,
            Lane::Direct => &mut self.others,
            Lane::Campaign => &mut self.campaigns,
        }
    }

    fn is_empty(&self) -> bool {
        self.accepted.is_empty()
            && self.urgent.is_empty()
            && self.others.is_empty()
            && self.campaigns.is_empty()
    }
}

impl Unclaimed {
    fn lock(&self) -> MutexGuard<'_, Rows> {
        lock(&self.0.rows)
    }

    /// A claim to messages that are accepted now with the lease of this node.
    pub fn accepting(&self, messages: Vec<MessageId>) -> Claim {
        self.claim(None, messages, Vec::new())
    }

    /// Claims the messages of this lane that were taken for nobody.
    pub fn taken_messages(&self, lane: Lane) -> Claim {
        let messages = std::mem::take(&mut self.lock().taken(lane).messages);
        let mut claim = self.claim(Some(lane), Vec::new(), Vec::new());
        claim.old.messages = messages;
        claim
    }

    /// Claims the waits of this lane that were taken for nobody.
    pub fn taken_waits(&self, lane: Lane) -> Claim {
        let waits = std::mem::take(&mut self.lock().taken(lane).waits);
        let mut claim = self.claim(Some(lane), Vec::new(), Vec::new());
        claim.old.waits = waits;
        claim
    }

    fn claim(&self, lane: Option<Lane>, messages: Vec<MessageId>, waits: Vec<DeliveryId>) -> Claim {
        Claim {
            unclaimed: self.clone(),
            lane,
            old: Held::default(),
            rows: Held { messages, waits },
        }
    }

    pub fn accepted(&self) -> Vec<MessageId> {
        let rows = self.lock();
        rows.accepted.iter().map(|(id, _)| *id).collect()
    }

    /// Forgets the accepted messages that were released, and those that were not found for too long.
    pub fn released(&self, ids: &[MessageId]) {
        let is_open =
            |(id, since): &(MessageId, Instant)| !ids.contains(id) && since.elapsed() < SEARCH_TIME;
        self.lock().accepted.retain(is_open);
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// Resolves when there are some.
    pub async fn added(&self) {
        while self.is_empty() {
            self.0.added.notified().await;
        }
    }
}

/// The rows that a transaction leases for a caller. Unless the claim is settled, they become unclaimed.
/// After a transaction that stored nothing this does no harm: only rows with the lease of this node are
/// released, and each take settles those of its lane before it takes others.
pub struct Claim {
    unclaimed: Unclaimed,
    /// `None` for accepted messages.
    lane: Option<Lane>,
    /// Those that the transaction releases, until it is committed. After that, another take may have
    /// them.
    pub old: Held,
    pub rows: Held,
}

impl Claim {
    /// The caller has them now, or nothing was stored.
    pub fn settle(&mut self) {
        self.rows = Held::default();
        self.released();
    }

    /// The transaction is committed.
    pub fn released(&mut self) {
        self.old = Held::default();
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let Held {
            mut messages,
            mut waits,
        } = std::mem::take(&mut self.rows);
        messages.append(&mut self.old.messages);
        waits.append(&mut self.old.waits);
        if messages.is_empty() && waits.is_empty() {
            return;
        }
        let mut rows = self.unclaimed.lock();
        if let Some(lane) = self.lane {
            let taken = rows.taken(lane);
            taken.messages.extend(messages);
            taken.waits.extend(waits);
        } else {
            let now = Instant::now();
            rows.accepted.extend(messages.iter().map(|id| (*id, now)));
        }
        drop(rows);
        self.unclaimed.0.added.notify_one();
    }
}
