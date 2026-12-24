//! Generation tracking for the locks participating in a Live Activity label scan.
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

pub(super) struct LabelState<T> {
    value: Mutex<T>,
    generation: AtomicU64,
}

impl<T: Default> Default for LabelState<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> LabelState<T> {
    pub(super) fn new(value: T) -> Self {
        Self {
            value: Mutex::new(value),
            generation: AtomicU64::new(0),
        }
    }

    pub(super) fn version(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    pub(super) fn lock(&self) -> Result<Guard<'_, T>, ()> {
        self.value
            .lock()
            .map(|value| Guard {
                value,
                generation: &self.generation,
                changed: false,
            })
            .map_err(|_| ())
    }

    /// Whether another holder has the lock now (a test of what runs under it).
    #[cfg(test)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) fn is_locked(&self) -> bool {
        matches!(
            self.value.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        )
    }

    #[cfg(test)]
    pub(super) fn clear_poison(&self) {
        self.value.clear_poison();
    }
}

pub(super) struct Guard<'a, T> {
    value: MutexGuard<'a, T>,
    generation: &'a AtomicU64,
    changed: bool,
}

impl<T> Deref for Guard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T> DerefMut for Guard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        if !self.changed {
            // Odd versions refuse scans while a mutation is still in progress.
            self.generation.fetch_add(1, Ordering::SeqCst);
            self.changed = true;
        }
        &mut self.value
    }
}

impl<T> Drop for Guard<'_, T> {
    fn drop(&mut self) {
        if self.changed {
            // Publish the completed mutation before releasing its lock.
            self.generation.fetch_add(1, Ordering::SeqCst);
        }
    }
}
