use std::{
    hash::{BuildHasher, RandomState},
    sync::{Mutex, MutexGuard, PoisonError},
};

/// A table in parts, each with a lock of its own, for what belongs to channels or users. Those in
/// the same part wait for each other, others do not.
pub struct Stripes<T> {
    hasher: RandomState,
    stripes: Box<[Mutex<T>]>,
}

impl<T: Default> Default for Stripes<T> {
    fn default() -> Self {
        Self {
            hasher: RandomState::new(),
            stripes: (0..Self::COUNT).map(|_| Mutex::default()).collect(),
        }
    }
}

impl<T> Stripes<T> {
    pub const COUNT: usize = 256;

    /// Locks the part with the channel or the user.
    pub fn of(&self, name: &str) -> MutexGuard<'_, T> {
        self.at(self.hasher.hash_one(name) as usize % Self::COUNT)
    }

    /// Adds up a number of every part.
    pub fn sum(&self, number: impl Fn(&T) -> usize) -> u32 {
        let parts = (0..Self::COUNT).map(|index| number(&self.at(index)));
        parts.sum::<usize>() as u32
    }

    /// Locks one of the [`Self::COUNT`] parts.
    pub fn at(&self, index: usize) -> MutexGuard<'_, T> {
        self.stripes[index]
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}
