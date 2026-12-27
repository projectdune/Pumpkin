//! Locks that count the changes made through them, so that something built from the value (the
//! chunk's packet) can tell whether it still matches.

use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{
    LockResult, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
};

/// A `Mutex` that counts the locks through which the value was borrowed mutably.
#[derive(Default)]
pub struct TrackedMutex<T> {
    value: Mutex<T>,
    changes: AtomicU64,
}

impl<T> TrackedMutex<T> {
    pub const fn new(value: T) -> Self {
        Self {
            value: Mutex::new(value),
            changes: AtomicU64::new(0),
        }
    }

    pub fn lock(&self) -> LockResult<Tracked<'_, MutexGuard<'_, T>>> {
        track(self.value.lock(), &self.changes)
    }

    #[must_use]
    pub fn changes(&self) -> u64 {
        self.changes.load(Ordering::Acquire)
    }
}

/// An `RwLock` that counts the write locks through which the value was borrowed mutably.
#[derive(Default)]
pub struct TrackedRwLock<T> {
    value: RwLock<T>,
    changes: AtomicU64,
}

impl<T> TrackedRwLock<T> {
    pub const fn new(value: T) -> Self {
        Self {
            value: RwLock::new(value),
            changes: AtomicU64::new(0),
        }
    }

    pub fn read(&self) -> LockResult<RwLockReadGuard<'_, T>> {
        self.value.read()
    }

    pub fn write(&self) -> LockResult<Tracked<'_, RwLockWriteGuard<'_, T>>> {
        track(self.value.write(), &self.changes)
    }

    /// Counts a change without one.
    pub fn touch(&self) {
        self.changes.fetch_add(1, Ordering::Release);
    }

    #[must_use]
    pub fn changes(&self) -> u64 {
        self.changes.load(Ordering::Acquire)
    }
}

/// A guard that counts one change when it is dropped after a mutable borrow, before the lock opens.
pub struct Tracked<'a, G> {
    guard: G,
    changes: &'a AtomicU64,
    changed: bool,
}

fn track<G>(locked: LockResult<G>, changes: &AtomicU64) -> LockResult<Tracked<'_, G>> {
    let tracked = |guard| Tracked {
        guard,
        changes,
        changed: false,
    };
    locked
        .map(tracked)
        .map_err(|poisoned| PoisonError::new(tracked(poisoned.into_inner())))
}

impl<G: Deref> Deref for Tracked<'_, G> {
    type Target = G::Target;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl<G: DerefMut> DerefMut for Tracked<'_, G> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.changed = true;
        &mut self.guard
    }
}

impl<G> Drop for Tracked<'_, G> {
    fn drop(&mut self) {
        if self.changed {
            self.changes.fetch_add(1, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_mutable_borrows_count() {
        let mutex = TrackedMutex::new(vec![1]);
        assert_eq!(mutex.lock().unwrap().len(), 1);
        assert_eq!(mutex.changes(), 0);
        mutex.lock().unwrap().push(2);
        assert_eq!(mutex.changes(), 1);

        let lock = TrackedRwLock::new(1);
        assert_eq!(*lock.read().unwrap() + *lock.read().unwrap(), 2);
        assert_eq!(*lock.write().unwrap(), 1);
        assert_eq!(lock.changes(), 0);
        *lock.write().unwrap() = 2;
        assert_eq!(lock.changes(), 1);
    }
}
