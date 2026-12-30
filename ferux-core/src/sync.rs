//! Locking.
//!
//! A [`SpinLock`] turns interrupts off while it is held. It is for a few steps, and for
//! data that interrupt handlers use. A [`Mutex`] lets other threads run while it is
//! held. Only threads can use it.

use core::cell::UnsafeCell;
use core::hint;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use crate::cpu::{self, InterruptsOff};
use crate::panic::{self, PanicToken};
pub use crate::thread::mutex::{Mutex, MutexGuard};

/// A spin lock: a lock that waits in a loop until it is free.
///
/// It gives one user at a time access to the value inside. While the lock is
/// held, interrupts are off on this CPU core, so an interrupt handler never
/// runs while the code it interrupted holds a lock. Otherwise a handler that
/// takes the same lock would wait forever. No other thread runs in that time
/// either, so no thread ever has to wait for one that is paused.
///
/// When the last lock is released, and no [`cpu::without_interrupts`] call is
/// running, interrupts come back on if they were on before.
///
/// Hold it only for a short time, because timer ticks can get lost meanwhile. The code
/// must not wait while it holds the lock. For longer work, use a [`Mutex`].
///
/// ```
/// use ferux_core::sync::SpinLock;
///
/// static COUNT: SpinLock<u32> = SpinLock::new(0);
/// *COUNT.lock() += 1;
/// assert_eq!(*COUNT.lock(), 1);
/// ```
///
/// Any thread can take the value out of the lock, so the value must be
/// [`Send`]. A raw pointer is not, so this does not compile:
///
/// ```compile_fail
/// use ferux_core::sync::SpinLock;
///
/// static POINTER: SpinLock<*const u8> = SpinLock::new(core::ptr::null());
/// ```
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
    /// During a panic report, this halts the CPU core instead. A value that
    /// the report needs must be behind a [`PanicLock`].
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
}

/// Access to the value of a locked [`SpinLock`]. Dropping it releases the
/// lock, then turns interrupts back on if no other lock is held and they
/// were on before.
///
/// It must be dropped by the thread that took the lock, so it is neither
/// `Send` nor `Sync`. A function that takes any value can have it:
///
/// ```
/// use ferux_core::sync::SpinLock;
///
/// fn take<T>(_: T) {}
///
/// static LOCK: SpinLock<u32> = SpinLock::new(0);
/// take(LOCK.lock());
/// ```
///
/// One that sends the value to another thread cannot, so this does not
/// compile:
///
/// ```compile_fail
/// use ferux_core::sync::SpinLock;
///
/// fn send<T: Send>(_: T) {}
///
/// static LOCK: SpinLock<u32> = SpinLock::new(0);
/// send(LOCK.lock());
/// ```
///
/// Sharing the guard with another thread does not compile either:
///
/// ```compile_fail
/// use ferux_core::sync::SpinLock;
///
/// fn share<T: Sync>(_: T) {}
///
/// static LOCK: SpinLock<u32> = SpinLock::new(0);
/// share(LOCK.lock());
/// ```
pub struct SpinLockGuard<'a, T> {
    lock: &'a SpinLock<T>,
    // Dropped after `drop` below has released the lock.
    _interrupts: InterruptsOff,
}

impl<T> Deref for SpinLockGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: The guard exists only while the lock is held, so no other
        // reference to the value is in use. The `Acquire` ordering in `lock`
        // makes the last holder's writes visible here.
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

/// A [`SpinLock`] whose value a panic report can use, even while the lock is
/// held. The outputs of the panic report are behind this lock.
///
/// The code that panicked may still have references to the value, so this
/// lock only gives out shared references.
///
/// A CPU exception can stop that code between any two instructions, also in
/// the middle of a change to the value. For the value, the report is then like
/// a second thread that uses it at the same time. So the value must be
/// [`Sync`], and the parts of it that change must be atomic:
///
/// ```
/// use core::sync::atomic::{AtomicU32, Ordering};
/// use ferux_core::sync::PanicLock;
///
/// let lock = PanicLock::new(AtomicU32::new(1));
/// lock.lock().store(2, Ordering::Relaxed);
/// assert_eq!(lock.lock().load(Ordering::Relaxed), 2);
/// ```
///
/// A [`Cell`](core::cell::Cell) is not `Sync`, so this does not compile:
///
/// ```compile_fail
/// use core::cell::Cell;
/// use ferux_core::sync::PanicLock;
///
/// let lock = PanicLock::new(Cell::new(1));
/// ```
///
/// Changing the value through a mutable reference does not compile either:
///
/// ```compile_fail
/// use ferux_core::sync::PanicLock;
///
/// let lock = PanicLock::new(1);
/// *lock.lock() = 2;
/// ```
pub struct PanicLock<T> {
    lock: SpinLock<()>,
    value: T,
}

// This type needs no `unsafe` code. It only gives out `&T`, and `T: Sync`
// means that any number of threads may use a `&T` at the same time. The code
// that an exception stopped is like a thread that never runs again. So a type
// that is only `Sync` because interrupts are off must not be used here: that
// does not stop exceptions. Such a type needs an `unsafe impl Sync`, which
// only this crate can have.
impl<T: Sync> PanicLock<T> {
    /// Creates an unlocked lock that holds `value`.
    pub const fn new(value: T) -> Self {
        Self {
            lock: SpinLock::new(()),
            value,
        }
    }

    /// Takes the lock, as [`SpinLock::lock`] does. During a panic report, this
    /// halts the CPU core instead. The report uses
    /// [`get_in_panic`](Self::get_in_panic).
    pub fn lock(&self) -> PanicLockGuard<'_, T> {
        PanicLockGuard {
            _lock: self.lock.lock(),
            value: &self.value,
        }
    }

    /// Returns the value for a panic report, whether the lock is held or not.
    ///
    /// If it is held, the code that holds it stopped for good when the panic
    /// began, so it may have made only some of its changes. The value is still
    /// safe to use, but parts of it may not match each other.
    pub fn get_in_panic(&self, _token: &PanicToken) -> &T {
        &self.value
    }
}

/// Shared access to the value of a locked [`PanicLock`]. Dropping it releases
/// the lock, as for a [`SpinLockGuard`].
pub struct PanicLockGuard<'a, T> {
    _lock: SpinLockGuard<'a, ()>,
    value: &'a T,
}

impl<T> Deref for PanicLockGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.value
    }
}

/// A value that is set once, while the kernel runs, and never changes after
/// that.
///
/// It starts with a value that [`get`](Self::get) does not return yet.
/// [`set`](Self::set) changes that value in place, so a large value never has
/// to be on the stack.
///
/// Unlike a [`OnceCell`](core::cell::OnceCell), it is [`Sync`], so it can be
/// in a `static` or a [`PanicLock`]. If a CPU exception stops the code in the
/// middle of [`set`](Self::set), the value counts as not set.
///
/// ```
/// use ferux_core::sync::{AlreadySet, SetOnce};
///
/// static VALUE: SetOnce<u32> = SetOnce::new(0);
/// assert_eq!(VALUE.get(), None);
/// assert_eq!(VALUE.set(|value| *value = 1), Ok(()));
/// assert_eq!(VALUE.set(|value| *value = 2), Err(AlreadySet));
/// assert_eq!(VALUE.get(), Some(&1));
/// ```
///
/// Another thread than the one that made the value may set it, so the value
/// must be [`Send`]. A `MutexGuard` is not, so this does not compile:
///
/// ```compile_fail
/// use ferux_core::sync::SetOnce;
/// use std::sync::MutexGuard;
///
/// fn shared<T: Sync>() {}
/// shared::<SetOnce<MutexGuard<'static, u32>>>();
/// ```
///
/// Every thread can use the value at the same time, so it must be `Sync` too:
///
/// ```compile_fail
/// use core::cell::Cell;
/// use ferux_core::sync::SetOnce;
///
/// static VALUE: SetOnce<Cell<u32>> = SetOnce::new(Cell::new(0));
/// ```
pub struct SetOnce<T> {
    /// [`EMPTY`], then [`WRITING`], then [`SET`]. It never goes back.
    state: AtomicU8,
    value: UnsafeCell<T>,
}

/// [`SetOnce`] has no value yet.
const EMPTY: u8 = 0;
/// A call of [`SetOnce::set`] is writing the value.
const WRITING: u8 = 1;
/// [`SetOnce`] has its value.
const SET: u8 = 2;

/// A [`SetOnce`] has its value already, or another call is setting it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AlreadySet;

// SAFETY: `set` changes the value from any thread, which is sound when `T` is
// `Send`. `get` gives `&T` to any number of threads, which is sound when `T`
// is `Sync`. The state keeps the two apart: only one call of `set` ever
// changes the value, and `get` reads it only after that call has finished.
unsafe impl<T: Send + Sync> Sync for SetOnce<T> {}

impl<T> SetOnce<T> {
    /// Creates a `SetOnce` that is not set. `start` is what
    /// [`set`](Self::set) gets to change.
    pub const fn new(start: T) -> Self {
        Self {
            state: AtomicU8::new(EMPTY),
            value: UnsafeCell::new(start),
        }
    }

    /// Lets `change` change the value in place. After that, the value is set.
    ///
    /// If it is already set, or another call is setting it, this returns an
    /// error, and `change` does not run.
    pub fn set(&self, change: impl FnOnce(&mut T)) -> Result<(), AlreadySet> {
        if self
            .state
            .compare_exchange(EMPTY, WRITING, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            return Err(AlreadySet);
        }
        // SAFETY: Only one call ever changes the state from `EMPTY`, so this
        // is the only mutable reference. `get` gives out no reference before
        // the state is `SET`, which happens below, when this one is no longer
        // used. `change` cannot keep it.
        change(unsafe { &mut *self.value.get() });
        // `Release` makes the value visible to a `get` that sees `SET`.
        self.state.store(SET, Ordering::Release);
        Ok(())
    }

    /// Returns the value, or `None` if no call of [`set`](Self::set) has
    /// finished.
    pub fn get(&self) -> Option<&T> {
        if self.state.load(Ordering::Acquire) != SET {
            return None;
        }
        // SAFETY: The state is `SET`, so the only change has finished, and the
        // `Acquire` ordering makes it visible here. Nothing changes the value
        // after that, so shared references to it are sound.
        Some(unsafe { &*self.value.get() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicU32;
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
    fn panic_lock_is_released_when_the_guard_is_dropped() {
        let lock = PanicLock::new(AtomicU32::new(0));
        let guard = lock.lock();
        guard.store(5, Ordering::Relaxed);
        assert!(lock.lock.locked.load(Ordering::Relaxed));
        drop(guard);
        // This would wait forever if the lock were still held.
        assert_eq!(lock.lock().load(Ordering::Relaxed), 5);
    }

    #[test]
    fn a_panic_report_can_use_a_value_that_is_in_use() {
        let lock = PanicLock::new(AtomicU32::new(1));
        // The code that panicked holds the lock and has a reference to the
        // value, for example in the panic message.
        let guard = lock.lock();
        let old: &AtomicU32 = &guard;
        let value = lock.get_in_panic(&PanicToken::for_test());
        value.store(2, Ordering::Relaxed);
        assert_eq!(old.load(Ordering::Relaxed), 2);
        old.store(3, Ordering::Relaxed);
        assert_eq!(value.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn set_once_keeps_the_first_value() {
        let value = SetOnce::new(0);
        assert_eq!(value.get(), None);
        assert_eq!(value.set(|value| *value = 1), Ok(()));
        // The panic shows that the second function does not run at all.
        assert_eq!(value.set(|_| panic!("it ran")), Err(AlreadySet));
        assert_eq!(value.get(), Some(&1));
    }

    #[test]
    fn set_once_has_no_value_while_it_is_being_set() {
        let value = SetOnce::new(0);
        let result = value.set(|new| {
            *new = 1;
            assert_eq!(value.get(), None);
            assert_eq!(value.set(|_| panic!("it ran")), Err(AlreadySet));
        });
        assert_eq!(result, Ok(()));
        assert_eq!(value.get(), Some(&1));
    }

    #[test]
    fn set_once_stays_empty_if_set_does_not_finish() {
        let value = SetOnce::new(0);
        // As if an exception had stopped `set` in the middle.
        value.state.store(WRITING, Ordering::Relaxed);
        assert_eq!(value.get(), None);
        assert_eq!(value.set(|value| *value = 1), Err(AlreadySet));
        assert_eq!(value.get(), None);
    }

    /// Under Miri, this also checks that `get` never reads a value that
    /// another thread is still writing.
    #[test]
    fn set_once_can_be_set_and_read_by_several_threads() {
        let value = SetOnce::new([0; 8]);
        let set = |i: u32| value.set(|value| value.fill(i)).is_ok();
        thread::scope(|scope| {
            let first = scope.spawn(|| set(1));
            let second = scope.spawn(|| set(2));
            while value.get().is_none() {
                thread::yield_now();
            }
            let number = value.get().unwrap()[0];
            assert_ne!(number, 0);
            assert_eq!(value.get(), Some(&[number; 8]));
            // Only one of the two calls set the value.
            assert_ne!(first.join().unwrap(), second.join().unwrap());
        });
    }
}
