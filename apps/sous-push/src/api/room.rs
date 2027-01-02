//! What requests use up while they run: slots, and the memory for their bodies.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::Relaxed},
};

/// The bodies of all requests that are being read.
const MAX_BODY_MEMORY: usize = 16 * 1024 * 1024;

/// A limited amount of something. The last quarter is only for small requests, so that many large ones
/// cannot keep out a login code.
pub struct Room {
    limit: usize,
    used: AtomicUsize,
}

impl Room {
    pub fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            used: AtomicUsize::new(0),
        })
    }

    /// The memory for bodies.
    pub fn for_bodies() -> Arc<Self> {
        Self::new(MAX_BODY_MEMORY)
    }

    pub fn used(&self) -> usize {
        self.used.load(Relaxed)
    }

    pub fn take(self: &Arc<Self>, amount: usize, is_small: bool) -> Option<Permit> {
        let permit = Permit {
            room: Arc::clone(self),
            amount: AtomicUsize::new(0),
        };
        permit.grow(amount, is_small).then_some(permit)
    }
}

/// A part of a [`Room`]. It is free again when this is dropped.
pub struct Permit {
    room: Arc<Room>,
    amount: AtomicUsize,
}

impl Permit {
    /// Takes more. When there is not enough, nothing changes.
    pub fn grow(&self, amount: usize, is_small: bool) -> bool {
        let Room { limit, used } = &*self.room;
        let limit = if is_small { *limit } else { limit - limit / 4 };
        let taken = used.try_update(Relaxed, Relaxed, |used| {
            Some(used + amount).filter(|used| *used <= limit)
        });
        if taken.is_ok() {
            self.amount.fetch_add(amount, Relaxed);
        }
        taken.is_ok()
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.room.used.fetch_sub(*self.amount.get_mut(), Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_a_quarter_for_small_requests() {
        let room = Room::new(8);
        let large: Vec<_> = (0..8).map_while(|_| room.take(1, false)).collect();
        assert_eq!(large.len(), 6);
        let small: Vec<_> = (0..8).map_while(|_| room.take(1, true)).collect();
        assert_eq!(small.len(), 2);
        assert_eq!(room.used(), 8);
        drop(large);
        assert!(room.take(7, true).is_none());
        assert!(room.take(6, true).is_some());
        drop(small);
        assert_eq!(room.used(), 0);
    }

    #[test]
    fn a_permit_grows_only_when_there_is_enough() {
        let room = Room::new(8);
        let permit = room.take(0, false).unwrap();
        assert!(permit.grow(6, false));
        assert!(!permit.grow(1, false));
        assert_eq!(room.used(), 6);
        drop(permit);
        assert_eq!(room.used(), 0);
    }

    #[test]
    fn one_slot_is_for_every_request() {
        assert!(Room::new(1).take(1, false).is_some());
    }
}
