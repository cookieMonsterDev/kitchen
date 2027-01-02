//! Memory that the lanes share. It is counted in pieces and in bytes, and a part of it is only for the
//! lanes that come first.

use std::{
    ops::{AddAssign, SubAssign},
    sync::{Arc, Mutex, MutexGuard},
};

use tokio::sync::Notify;

use crate::{locks, model::Lane};

pub const LANES: usize = Lane::ALL.len();

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Size {
    pub count: usize,
    pub bytes: usize,
}

impl AddAssign for Size {
    fn add_assign(&mut self, other: Self) {
        self.count += other.count;
        self.bytes += other.bytes;
    }
}

impl SubAssign for Size {
    fn sub_assign(&mut self, other: Self) {
        self.count -= other.count;
        self.bytes -= other.bytes;
    }
}

pub struct Budget {
    /// What each lane can use together with those after it.
    limits: [Size; LANES],
    /// What each lane uses together with those after it.
    used: Mutex<[Size; LANES]>,
    freed: Notify,
}

impl Budget {
    pub fn new(limits: [Size; LANES]) -> Arc<Self> {
        Arc::new(Self {
            limits,
            used: Mutex::default(),
            freed: Notify::new(),
        })
    }

    pub fn try_take(self: &Arc<Self>, lane: Lane, size: Size) -> Option<Portion> {
        let mut used = self.lock();
        // What is larger than the limit goes alone. Otherwise it would wait forever.
        let is_unused = used[0] == Size::default();
        let fits = |level: usize| {
            let (used, limit) = (used[level], self.limits[level]);
            used.count + size.count <= limit.count && used.bytes + size.bytes <= limit.bytes
        };
        if !is_unused && !(0..=lane as usize).all(fits) {
            return None;
        }
        Some(self.add(&mut used, lane, size))
    }

    /// Waits until there is room.
    pub async fn take(self: &Arc<Self>, lane: Lane, size: Size) -> Portion {
        loop {
            let freed = self.freed.notified();
            tokio::pin!(freed);
            freed.as_mut().enable();
            if let Some(portion) = self.try_take(lane, size) {
                return portion;
            }
            freed.await;
        }
    }

    /// Counts what is in memory already.
    pub fn take_anyway(self: &Arc<Self>, lane: Lane, size: Size) -> Portion {
        self.add(&mut self.lock(), lane, size)
    }

    fn add(self: &Arc<Self>, used: &mut [Size; LANES], lane: Lane, size: Size) -> Portion {
        for used in &mut used[..=lane as usize] {
            *used += size;
        }
        Portion {
            budget: Arc::clone(self),
            lane,
            size,
        }
    }

    /// What this lane could take now.
    pub fn free(&self, lane: Lane) -> Size {
        let used = self.lock();
        let levels = self.limits.iter().zip(used.iter()).take(lane as usize + 1);
        let free = levels.map(|(limit, used)| Size {
            count: limit.count.saturating_sub(used.count),
            bytes: limit.bytes.saturating_sub(used.bytes),
        });
        free.reduce(|one, other| Size {
            count: one.count.min(other.count),
            bytes: one.bytes.min(other.bytes),
        })
        .unwrap_or_default()
    }

    pub fn used(&self) -> Size {
        self.lock()[0]
    }

    /// Resolves when nothing is used.
    pub async fn emptied(&self) {
        loop {
            let freed = self.freed.notified();
            tokio::pin!(freed);
            freed.as_mut().enable();
            if self.used() == Size::default() {
                return;
            }
            freed.await;
        }
    }

    fn lock(&self) -> MutexGuard<'_, [Size; LANES]> {
        locks::lock(&self.used)
    }
}

/// A part of a budget. It is given back when it is dropped.
pub struct Portion {
    budget: Arc<Budget>,
    lane: Lane,
    size: Size,
}

impl Portion {
    /// Moves a part of it, or what is left, into a portion of its own.
    pub fn split(&mut self, size: Size) -> Self {
        let size = Size {
            count: size.count.min(self.size.count),
            bytes: size.bytes.min(self.size.bytes),
        };
        self.size -= size;
        Self {
            budget: Arc::clone(&self.budget),
            lane: self.lane,
            size,
        }
    }

    /// Adds another portion of the same budget and lane.
    pub fn merge(&mut self, mut other: Self) {
        self.size += std::mem::take(&mut other.size);
    }
}

impl Drop for Portion {
    fn drop(&mut self) {
        if self.size == Size::default() {
            return;
        }
        for used in &mut self.budget.lock()[..=self.lane as usize] {
            *used -= self.size;
        }
        self.budget.freed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::timeout;

    use super::*;

    const fn size(count: usize, bytes: usize) -> Size {
        Size { count, bytes }
    }

    fn budget() -> Arc<Budget> {
        Budget::new([size(10, 1000), size(8, 800), size(6, 600)])
    }

    #[test]
    fn lanes_that_come_later_leave_room_for_those_before_them() {
        for (lane, count) in [(Lane::Urgent, 10), (Lane::Direct, 8), (Lane::Campaign, 6)] {
            let budget = budget();
            let mut portions = Vec::new();
            while let Some(portion) = budget.try_take(lane, size(1, 10)) {
                portions.push(portion);
            }
            assert_eq!(portions.len(), count, "{lane:?}");
            assert_eq!(budget.free(lane).count, 0);
            assert_eq!(budget.free(Lane::Urgent).count, 10 - count);
        }
    }

    #[test]
    fn work_that_comes_first_takes_room_from_the_others() {
        let budget = budget();
        let _urgent = budget.try_take(Lane::Urgent, size(7, 70)).unwrap();
        assert!(budget.try_take(Lane::Direct, size(4, 40)).is_none());
        let _direct = budget.try_take(Lane::Direct, size(3, 30)).unwrap();
        assert_eq!(budget.used(), size(10, 100));
    }

    #[test]
    fn bytes_are_limited_like_pieces() {
        let budget = budget();
        let _direct = budget.try_take(Lane::Direct, size(1, 790)).unwrap();
        assert!(budget.try_take(Lane::Direct, size(1, 11)).is_none());
        assert!(budget.try_take(Lane::Urgent, size(1, 210)).is_some());
    }

    #[test]
    fn what_is_larger_than_the_limit_goes_alone() {
        let budget = budget();
        let portion = budget.try_take(Lane::Direct, size(1, 9999)).unwrap();
        assert!(budget.try_take(Lane::Urgent, size(1, 1)).is_none());
        drop(portion);
        let _small = budget.try_take(Lane::Urgent, size(1, 1)).unwrap();
        assert!(budget.try_take(Lane::Direct, size(1, 9999)).is_none());
    }

    #[test]
    fn a_share_is_given_back_in_parts() {
        let budget = budget();
        let mut portion = budget.take_anyway(Lane::Direct, size(20, 200));
        let mut part = portion.split(size(5, 50));
        assert_eq!(budget.used(), size(20, 200));
        drop(portion);
        assert_eq!(budget.used(), size(5, 50));
        part.merge(budget.take_anyway(Lane::Direct, size(1, 10)));
        assert_eq!(part.split(size(99, 1)).size, size(6, 1));
        drop(part);
        assert_eq!(budget.used(), Size::default());
    }

    #[tokio::test(start_paused = true)]
    async fn waits_until_there_is_room() {
        let budget = budget();
        let portion = budget.take(Lane::Direct, size(8, 8)).await;
        let next = budget.take(Lane::Direct, size(1, 1));
        tokio::pin!(next);
        assert!(timeout(Duration::from_secs(9), &mut next).await.is_err());
        drop(portion);
        drop(next.await);
        budget.emptied().await;
    }
}
