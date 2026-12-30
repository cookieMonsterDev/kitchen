//! How many messages each user gets, and how many requests each app makes for its user.

use std::{
    collections::HashMap,
    hash::{BuildHasher, RandomState},
    num::NonZeroU32,
    sync::Mutex,
    time::Duration,
};

use tokio::time::Instant;

use crate::{locks, rate::nanoseconds};

/// Above this, those that were served longest ago are forgotten, and can begin again.
const MAX_USERS: usize = 100_000;

const MINUTE: Duration = Duration::from_mins(1);

/// Names a user of an app, and who asks.
pub type UserHash = u64;

/// Some users are over the limit, so nobody was counted.
#[derive(Debug, PartialEq, Eq)]
pub struct OverLimit {
    pub users: usize,
    /// When all of them may be asked for again.
    pub retry_after: Duration,
}

/// Uses that were counted, and can be given back.
#[derive(Default)]
pub struct CountedUses {
    /// Sorted.
    users: Vec<UserHash>,
    /// In nanoseconds, like those of [`UserLimits`].
    each: u64,
    at: u64,
}

/// Counts in memory, so each node counts for itself.
pub struct UserLimits {
    hasher: RandomState,
    start: Instant,
    /// When the uses of each user so far would have ended one after another, in nanoseconds since the
    /// start. A user whose time is over is like one who is not here.
    ends: Mutex<HashMap<UserHash, u64>>,
}

impl UserLimits {
    pub fn new() -> Self {
        Self {
            hasher: RandomState::new(),
            start: Instant::now(),
            ends: Mutex::default(),
        }
    }

    /// `api_key` is `None` for an app that asks for its own user.
    pub fn hash(&self, api_key: Option<&str>, app: &str, user: &str) -> UserHash {
        self.hasher.hash_one((api_key, app, user))
    }

    /// Counts one use for each element of `users`, which can name a user several times. After a pause,
    /// a user has all uses of a minute at once.
    pub fn take(
        &self,
        per_minute: NonZeroU32,
        mut users: Vec<UserHash>,
    ) -> Result<CountedUses, OverLimit> {
        users.sort_unstable();
        let uses = || users.chunk_by(UserHash::eq);
        let each = nanoseconds(MINUTE) / u64::from(per_minute.get());
        let now = nanoseconds(self.start.elapsed());
        let last_end = now + nanoseconds(MINUTE);
        let end_of = |ends: &HashMap<_, _>, uses: &[UserHash]| {
            let current: u64 = ends.get(&uses[0]).copied().unwrap_or_default();
            current.max(now) + each * uses.len() as u64
        };

        let mut ends = locks::lock(&self.ends);
        let too_late = uses()
            .map(|uses| end_of(&ends, uses).saturating_sub(last_end))
            .filter(|wait| *wait > 0);
        let (count, wait) = too_late.fold((0, 0), |(count, longest), wait| {
            (count + 1, longest.max(wait))
        });
        if count > 0 {
            return Err(OverLimit {
                users: count,
                retry_after: Duration::from_nanos(wait).min(MINUTE),
            });
        }
        for uses in uses() {
            let end = end_of(&ends, uses);
            ends.insert(uses[0], end);
        }
        if ends.len() > MAX_USERS {
            forget_some(&mut ends, now);
        }
        drop(ends);
        Ok(CountedUses {
            users,
            each,
            at: now,
        })
    }

    /// For uses that did not happen. The time since they were counted has already given a part of them
    /// back, which the user can have used again.
    pub fn give_back(&self, counted: CountedUses) {
        let passed = nanoseconds(self.start.elapsed()) - counted.at;
        let mut ends = locks::lock(&self.ends);
        for uses in counted.users.chunk_by(UserHash::eq) {
            if let Some(end) = ends.get_mut(&uses[0]) {
                let left = (counted.each * uses.len() as u64).saturating_sub(passed);
                *end = end.saturating_sub(left);
            }
        }
    }
}

/// Forgets a tenth more than needed, so that this is rare.
fn forget_some(ends: &mut HashMap<UserHash, u64>, now: u64) {
    const KEPT: usize = MAX_USERS / 10 * 9;
    ends.retain(|_, end| *end > now);
    if ends.len() > KEPT {
        let mut times: Vec<_> = ends.values().copied().collect();
        let last_forgotten = times.len() - KEPT - 1;
        let (_, last_forgotten, _) = times.select_nth_unstable(last_forgotten);
        ends.retain(|_, end| *end > *last_forgotten);
    }
}

#[cfg(test)]
mod tests {
    use tokio::time::advance;

    use super::*;

    const TWO: NonZeroU32 = NonZeroU32::new(2).unwrap();

    #[tokio::test(start_paused = true)]
    async fn a_user_has_the_uses_of_a_minute_at_once_and_then_the_rate() {
        let limits = UserLimits::new();
        assert!(limits.take(TWO, vec![1]).is_ok());
        assert!(limits.take(TWO, vec![1]).is_ok());
        let refused = OverLimit {
            users: 1,
            retry_after: Duration::from_secs(30),
        };
        assert_eq!(limits.take(TWO, vec![1]).err(), Some(refused));
        assert!(limits.take(TWO, vec![2]).is_ok());
        advance(Duration::from_secs(30)).await;
        assert!(limits.take(TWO, vec![1]).is_ok());
        assert!(limits.take(TWO, vec![1]).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn uses_that_are_given_back_were_never_counted() {
        let limits = UserLimits::new();
        let taken = limits.take(TWO, vec![2, 1, 1]).unwrap();
        limits.give_back(taken);
        assert!(limits.take(TWO, vec![1, 1, 2, 2]).is_ok());
    }

    /// Otherwise a user would get more than the limit when the database answers late.
    #[tokio::test(start_paused = true)]
    async fn gives_back_only_what_the_time_has_not() {
        let limits = UserLimits::new();
        let taken = limits.take(TWO, vec![1]).unwrap();
        advance(Duration::from_secs(20)).await;
        limits.take(TWO, vec![1]).unwrap();
        limits.give_back(taken);
        // The first one had 10 of its 30 seconds left, and the second one still has all of them.
        limits.take(TWO, vec![1]).unwrap();
        let refused = limits.take(TWO, vec![1]).err().unwrap();
        assert_eq!(refused.retry_after, Duration::from_secs(30));

        let taken = limits.take(TWO, vec![3]).unwrap();
        advance(Duration::from_secs(40)).await;
        limits.take(TWO, vec![3, 3]).unwrap();
        limits.give_back(taken);
        assert!(limits.take(TWO, vec![3]).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn counts_all_users_of_a_request_or_none() {
        let limits = UserLimits::new();
        limits.take(TWO, vec![1, 1, 2, 2]).unwrap();
        let refused = limits.take(TWO, vec![3, 2, 1, 3]).err().unwrap();
        assert_eq!(refused.users, 2);
        assert!(limits.take(TWO, vec![3, 3]).is_ok());
        let refused = limits.take(TWO, vec![4; 5]).err().unwrap();
        assert_eq!(refused.users, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn forgets_those_that_were_served_longest_ago() {
        let limits = UserLimits::new();
        let users = |from: usize| (from..from + MAX_USERS / 2).map(|user| user as UserHash);
        limits.take(TWO, users(0).collect()).unwrap();
        advance(Duration::from_secs(1)).await;
        limits.take(TWO, users(MAX_USERS / 2).collect()).unwrap();
        limits.take(TWO, vec![UserHash::MAX; 2]).unwrap();
        let count = limits.ends.lock().unwrap().len();
        assert!((MAX_USERS / 2..=MAX_USERS).contains(&count), "{count}");
        assert!(limits.take(TWO, vec![UserHash::MAX]).is_err());

        advance(MINUTE * 2).await;
        for from in [2, 3] {
            limits.take(TWO, users(from * MAX_USERS).collect()).unwrap();
        }
        limits.take(TWO, vec![UserHash::MAX]).unwrap();
        assert!(limits.ends.lock().unwrap().len() <= MAX_USERS);
    }

    #[test]
    fn a_user_belongs_to_an_app_and_to_who_asks() {
        let limits = UserLimits::new();
        let ann = limits.hash(Some("web"), "shop", "ann");
        assert_eq!(ann, limits.hash(Some("web"), "shop", "ann"));
        for other in [
            limits.hash(None, "shop", "ann"),
            limits.hash(Some("web"), "blog", "ann"),
            limits.hash(Some("web"), "shop", "bob"),
        ] {
            assert_ne!(ann, other);
        }
    }
}
