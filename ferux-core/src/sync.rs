//! Locking.

use core::cell::UnsafeCell;
use core::hint;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};

use crate::cpu::{self, InterruptsOff};
use crate::panic::{self, PanicToken};

/// A spin lock: a lock that waits in a loop until it is free.
///
/// It gives one user at a time access to the value inside. While the lock is
/// held, interrupts are off on this CPU core, so an interrupt handler never
/// runs while the code it interrupted holds a lock. Otherwise a handler that
/// takes the same lock would wait forever. When the last lock is released,
/// and no [`cpu::without_interrupts`] call is running, interrupts come back
/// on if they were on before.
pub struct SpinLock<T> {
    locked: AtomicBool,
    value: UnsafeCell<T>,
}

// SAFETY: The lock lets only one user at a time reach the value, so sharing a
// `SpinLock` between threads is the same as sending the value from one thread
// to another. That is sound when `T` is `Send`.
unsafe impl<T: Send> Sync for SpinLock<T> {}

impl<T> SpinLock<T> {
    /// Creates an unlocked lock that holds `value`.
    pub const fn new(value: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }

    /// Turns interrupts off, waits until the lock is free, then takes it. The
    /// lock is released when the returned guard is dropped.
    ///
    /// During a panic report, this halts the CPU core instead. The report
    /// uses [`lock_in_panic`](Self::lock_in_panic).
    pub fn lock(&self) -> SpinLockGuard<'_, T> {
        if panic::is_panicking() {
            cpu::halt_forever();
        }
        // Interrupts go off before the lock is taken, so no handler can run
        // while it is held.
        let interrupts = InterruptsOff::new();
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            // Wait with plain reads until the lock looks free, then try again.
            while self.locked.load(Ordering::Relaxed) {
                hint::spin_loop();
            }
        }
        SpinLockGuard {
            lock: self,
            _interrupts: interrupts,
        }
    }

    /// Takes the lock for a panic report, even if it is held.
    ///
    /// A held lock belongs to code that stopped for good when the panic began
    /// (see [`crate::panic`]), so its guard is never used again. The value
    /// may be in the middle of a change. The returned guard borrows the
    /// token, so there is only one such guard at a time.
    pub fn lock_in_panic<'a>(&'a self, _token: &'a mut PanicToken) -> SpinLockGuard<'a, T> {
        // The panic handler has turned interrupts off already. The guard
        // counts this lock like any other, so they stay off.
        let interrupts = InterruptsOff::new();
        // `Acquire`, as in `lock`, makes the last holder's writes visible.
        self.locked.swap(true, Ordering::Acquire);
        SpinLockGuard {
            lock: self,
            _interrupts: interrupts,
        }
    }
}

/// Access to the value of a locked [`SpinLock`]. Dropping it releases the
/// lock, then turns interrupts back on if no other lock is held and they
/// were on before.
///
/// It must be dropped on the CPU core that took the lock, so it is neither
/// `Send` nor `Sync`.
pub struct SpinLockGuard<'a, T> {
    lock: &'a SpinLock<T>,
    // Dropped after `drop` below has released the lock.
    _interrupts: InterruptsOff,
}

impl<T> Deref for SpinLockGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: The guard exists only while the lock is held, so no other
        // reference to the value is in use. A guard from `lock_in_panic` can
        // exist next to an older guard, but the older guard's code never runs
        // again (see `crate::panic`). The `Acquire` ordering in `lock` makes
        // the last holder's writes visible here.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> DerefMut for SpinLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: As in `deref`, and `&mut self` makes this the only
        // reference through this guard.
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T> Drop for SpinLockGuard<'_, T> {
    fn drop(&mut self) {
        // `Release` makes this holder's writes visible to the next holder.
        self.lock.locked.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn lock_gives_access_to_the_value() {
        let lock = SpinLock::new(1);
        *lock.lock() += 1;
        assert_eq!(*lock.lock(), 2);
    }

    #[test]
    fn lock_is_released_when_the_guard_is_dropped() {
        let lock = SpinLock::new(0);
        drop(lock.lock());
        // This would wait forever if the lock were still held.
        *lock.lock() = 5;
        assert_eq!(*lock.lock(), 5);
    }

    #[test]
    fn threads_do_not_lose_updates() {
        // Miri runs code much more slowly, so it gets fewer rounds.
        const ROUNDS: u32 = if cfg!(miri) { 1_000 } else { 10_000 };
        let lock = Arc::new(SpinLock::new(0u32));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let lock = Arc::clone(&lock);
                thread::spawn(move || {
                    for _ in 0..ROUNDS {
                        *lock.lock() += 1;
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(*lock.lock(), 4 * ROUNDS);
    }

    #[test]
    fn lock_in_panic_takes_a_held_lock() {
        let lock = SpinLock::new(1);
        // A holder that never releases the lock, like code that panicked.
        std::mem::forget(lock.lock());
        let mut token = PanicToken::for_test();
        *lock.lock_in_panic(&mut token) += 1;
        // The guard from `lock_in_panic` releases the lock when dropped.
        assert_eq!(*lock.lock(), 2);
    }
}
