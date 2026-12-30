//! The mutex: a lock that lets other threads run while it is held.
//!
//! [`Owner`] says which thread has the mutex. Everything follows from these rules:
//!
//! - **Only the owner reaches the value.** A guard exists only while its thread is
//!   the owner. It cannot move to another thread, and a thread that is the owner
//!   already gets no second one.
//! - **The owner changes only behind one [`SpinLock`].** So interrupts are off, and
//!   no other thread runs in the middle of a change. The timer can pause a thread
//!   before or after a change, but then the owner is known.
//! - **The mutex is handed over.** The thread that unlocks it makes the one that waits
//!   longest the owner, in the same step in which it wakes it. So the mutex is never
//!   free while a thread waits, and nobody can take it before the woken thread runs.
//! - **No wakeup is missed.** [`WaitQueue::wait_until`] keeps interrupts off from the
//!   look at the owner until the thread is in the queue.
//!
//! The first two rules make the `unsafe` code sound. The other two only decide who is
//! next, and that nobody waits forever.

use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};

use super::WaitQueue;
use crate::sync::SpinLock;
use crate::{cpu, panic};

/// A lock for threads: a thread that finds it locked sleeps until it gets the lock.
///
/// It gives one thread at a time access to the value inside. Interrupts stay on while
/// it is held, so other threads run and timer ticks arrive. The thread that holds it
/// may wait and may yield. The threads get the mutex in the order in which they asked
/// for it.
///
/// Use it for work that takes long. A [`SpinLock`] is right for a few steps, and it is
/// the only choice for data that interrupt handlers use.
///
/// ```no_run
/// use ferux_core::sync::Mutex;
///
/// static NAMES: Mutex<Vec<String>> = Mutex::new(Vec::new());
///
/// fn add(name: &str) {
///     NAMES.lock().push(name.to_string());
/// }
/// ```
///
/// Any thread can take the value out of the mutex, so the value must be [`Send`]. A
/// number is:
///
/// ```
/// use ferux_core::sync::Mutex;
///
/// static NUMBER: Mutex<usize> = Mutex::new(0);
/// ```
///
/// A raw pointer is not, so this does not compile:
///
/// ```compile_fail
/// use ferux_core::sync::Mutex;
///
/// static NUMBER: Mutex<*const u8> = Mutex::new(core::ptr::null());
/// ```
pub struct Mutex<T> {
    owner: SpinLock<Owner>,
    /// The threads that wait for the mutex.
    queue: WaitQueue,
    value: UnsafeCell<T>,
}

// SAFETY: The mutex lets only one thread at a time reach the value, so sharing a
// `Mutex` between threads is the same as sending the value from one thread to another.
// That is sound when `T` is `Send`.
unsafe impl<T: Send> Sync for Mutex<T> {}

impl<T> Mutex<T> {
    /// Creates an unlocked mutex that holds `value`.
    pub const fn new(value: T) -> Self {
        Self {
            owner: SpinLock::new(Owner(None)),
            queue: WaitQueue::new(),
            value: UnsafeCell::new(value),
        }
    }

    /// Lets other threads run until this thread gets the mutex. The mutex is unlocked
    /// when the returned guard is dropped.
    ///
    /// During a panic report, this halts the CPU core instead.
    ///
    /// Nothing notices two threads that each wait for a mutex of the other one. Both
    /// then wait for good.
    ///
    /// # Panics
    ///
    /// Panics if this thread has the mutex already, because it would wait for itself
    /// forever.
    ///
    /// Also panics if threads are not started, or if the code may not wait (see
    /// [`cpu::may_wait`]): if a [`SpinLock`] is held, if interrupts are off, or in a
    /// handler. This does not depend on whether the mutex is free, so a mistake shows
    /// up early.
    #[track_caller]
    pub fn lock(&self) -> MutexGuard<'_, T> {
        let me = calling_thread();
        // A statement of its own, so the owner is not locked during the panic. The
        // answer stays right afterwards: only this thread can take the mutex for itself,
        // and it is handed the mutex only while it waits.
        let twice = self.owner.lock().is(me);
        assert!(!twice, "a thread locked a mutex that it holds already");
        wait(&self.queue, || {
            let mut owner = self.owner.lock();
            // After a wait, the mutex was handed over, and this thread is the owner.
            (owner.is(me) || owner.take(me)).then_some(())
        });
        MutexGuard::new(self)
    }

    /// Returns a guard if the mutex is free, and `None` if it is locked, also by this
    /// thread. It never waits.
    ///
    /// During a panic report, this halts the CPU core instead.
    ///
    /// # Panics
    ///
    /// Panics if threads are not started, or if the code may not wait, as
    /// [`lock`](Self::lock) does. In a handler, the owner would be the interrupted
    /// thread, which knows nothing about it.
    #[track_caller]
    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        let me = calling_thread();
        let taken = self.owner.lock().take(me);
        taken.then(|| MutexGuard::new(self))
    }
}

/// Access to the value of a locked [`Mutex`]. Dropping it unlocks the mutex, or hands
/// it over to the thread that waits longest. That thread gets its turn after all
/// threads that are ready now.
///
/// If the guard is not dropped, for example with [`mem::forget`](core::mem::forget),
/// the mutex stays locked for good, also after the thread has ended.
///
/// During a panic report, dropping it does nothing. The mutex stays locked, and no
/// other thread runs any more.
///
/// It must be dropped by the thread that locked the mutex, so it is neither `Send` nor
/// `Sync`. A function that takes any value can have it:
///
/// ```no_run
/// use ferux_core::sync::Mutex;
///
/// fn take<T>(_: T) {}
///
/// static NUMBER: Mutex<u32> = Mutex::new(0);
/// take(NUMBER.lock());
/// ```
///
/// One that sends the value to another thread cannot, so this does not compile:
///
/// ```compile_fail
/// use ferux_core::sync::Mutex;
///
/// fn send<T: Send>(_: T) {}
///
/// static NUMBER: Mutex<u32> = Mutex::new(0);
/// send(NUMBER.lock());
/// ```
///
/// Sharing the guard with another thread does not compile either:
///
/// ```compile_fail
/// use ferux_core::sync::Mutex;
///
/// fn share<T: Sync>(_: T) {}
///
/// static NUMBER: Mutex<u32> = Mutex::new(0);
/// share(NUMBER.lock());
/// ```
#[must_use = "the mutex is unlocked at once if the guard is not kept"]
pub struct MutexGuard<'a, T> {
    mutex: &'a Mutex<T>,
    _not_send: PhantomData<*const ()>,
}

impl<'a, T> MutexGuard<'a, T> {
    /// Call it only right after the running thread has become the owner, once each time.
    fn new(mutex: &'a Mutex<T>) -> Self {
        Self {
            mutex,
            _not_send: PhantomData,
        }
    }
}

impl<T> Deref for MutexGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: The thread of this guard is the owner of the mutex as long as the guard
        // exists, and it has no other guard. No other thread has one, so no `&mut` to the
        // value is in use. The guard cannot leave its thread. The last owner has changed
        // `Owner` after its last use of the value, and this thread has read `Owner` after
        // that, both behind the same `SpinLock`. So the writes are visible here.
        unsafe { &*self.mutex.value.get() }
    }
}

impl<T> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: As in `deref`, and `&mut self` makes this the only reference through
        // this guard.
        unsafe { &mut *self.mutex.value.get() }
    }
}

impl<T> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        // The message of a panic can own a guard. Taking the lock of the owner would halt
        // the CPU core in the middle of the report.
        if panic::is_panicking() {
            return;
        }
        let me = running_thread().expect("a guard exists only in a thread");
        let mut owner = self.mutex.owner.lock();
        owner.pass_on(me, || self.mutex.queue.wake_next());
    }
}

/// Which thread has the mutex: its number, or `None` if the mutex is free. The number
/// of a thread is never used again, so a later thread is never mixed up with one that
/// ended without unlocking.
struct Owner(Option<u64>);

impl Owner {
    /// Whether the thread `me` has the mutex.
    fn is(&self, me: u64) -> bool {
        self.0 == Some(me)
    }

    /// Gives the mutex to the thread `me` if it is free. Returns whether it was.
    fn take(&mut self, me: u64) -> bool {
        let free = self.0.is_none();
        if free {
            self.0 = Some(me);
        }
        free
    }

    /// Takes the mutex from the thread `me`, and gives it to the one that `next` wakes.
    /// If that is none, the mutex is free.
    ///
    /// # Panics
    ///
    /// Panics if `me` does not have the mutex. Then `next` does not run.
    fn pass_on(&mut self, me: u64, next: impl FnOnce() -> Option<u64>) {
        assert!(
            self.is(me),
            "a thread unlocked a mutex that it does not have"
        );
        self.0 = next();
    }
}

/// Returns the number of the running thread, and checks that it may lock a mutex.
#[track_caller]
fn calling_thread() -> u64 {
    if panic::is_panicking() {
        cpu::halt_forever();
    }
    let me = running_thread().expect("a mutex must not be locked before threads are started");
    // On the host, code can always wait.
    #[cfg(target_os = "none")]
    assert!(
        cpu::may_wait(),
        "a mutex must not be locked with a spin lock held, with interrupts off, or in a handler"
    );
    me
}

/// Returns the number of the running thread, or `None` if threads are not started.
fn running_thread() -> Option<u64> {
    #[cfg(not(test))]
    {
        super::current().map(|thread| thread.number())
    }
    #[cfg(test)]
    {
        tests::NUMBER.get()
    }
}

/// Lets other threads run until `check` succeeds.
#[track_caller]
fn wait(queue: &WaitQueue, mut check: impl FnMut() -> Option<()>) {
    #[cfg(target_os = "none")]
    queue.wait_until(&mut check);
    // Threads never start on the host, so only the unit tests get here. They use threads
    // of the host, which do not need the queue.
    #[cfg(not(target_os = "none"))]
    {
        let _ = queue;
        while check().is_none() {
            core::hint::spin_loop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::table::{Table, Waiting};
    use super::*;
    use std::cell::Cell;
    use std::collections::VecDeque;
    use std::mem;
    use std::thread;

    std::thread_local! {
        /// The number of this thread of the host, as if the scheduler had started it.
        pub(super) static NUMBER: Cell<Option<u64>> = const { Cell::new(None) };
    }

    #[test]
    fn a_mutex_gives_access_to_the_value() {
        NUMBER.set(Some(3));
        let mutex = Mutex::new(1);
        let mut guard = mutex.lock();
        assert_eq!(*guard, 1);
        *guard += 1;
        drop(guard);
        assert_eq!(*mutex.lock(), 2);
        *mutex.try_lock().unwrap() += 1;
        assert_eq!(*mutex.lock(), 3);
    }

    #[test]
    fn try_lock_fails_while_the_mutex_is_locked() {
        NUMBER.set(Some(3));
        let mutex = Mutex::new(());
        let guard = mutex.lock();
        assert!(mutex.try_lock().is_none());
        thread::scope(|scope| {
            scope.spawn(|| {
                NUMBER.set(Some(4));
                assert!(mutex.try_lock().is_none());
            });
        });
        drop(guard);
        let guard = mutex.try_lock();
        assert!(guard.is_some());
        assert!(mutex.try_lock().is_none());
    }

    #[test]
    fn a_forgotten_guard_keeps_the_mutex_locked() {
        NUMBER.set(Some(3));
        let mutex = Mutex::new(());
        mem::forget(mutex.lock());
        assert!(mutex.try_lock().is_none());
        // Another thread does not get it either.
        NUMBER.set(Some(4));
        assert!(mutex.try_lock().is_none());
    }

    #[test]
    #[should_panic(expected = "a thread locked a mutex that it holds already")]
    fn locking_twice_panics() {
        NUMBER.set(Some(3));
        let mutex = Mutex::new(());
        // Forgotten, because a guard would be dropped while the test panics.
        mem::forget(mutex.lock());
        let _guard = mutex.lock();
    }

    #[test]
    #[should_panic(expected = "a mutex must not be locked before threads are started")]
    fn lock_panics_before_threads_are_started() {
        let mutex = Mutex::new(());
        let _guard = mutex.lock();
    }

    #[test]
    #[should_panic(expected = "a mutex must not be locked before threads are started")]
    fn try_lock_panics_before_threads_are_started() {
        let mutex = Mutex::new(());
        let _guard = mutex.try_lock();
    }

    #[test]
    #[should_panic(expected = "a thread unlocked a mutex that it does not have")]
    fn only_the_owner_can_unlock() {
        let mut owner = Owner(None);
        assert!(owner.take(3));
        owner.pass_on(4, || panic!("it woke a thread"));
    }

    /// Under Miri, this also checks that no thread uses the value while another one still
    /// does, and that each one sees the changes of the last one.
    #[test]
    fn threads_do_not_lose_updates() {
        const ROUNDS: u32 = if cfg!(miri) { 200 } else { 10_000 };
        let mutex = Mutex::new([0u32; 2]);
        thread::scope(|scope| {
            for number in 0..4 {
                let mutex = &mutex;
                scope.spawn(move || {
                    NUMBER.set(Some(number));
                    for round in 0..ROUNDS {
                        let mut guard = mutex.lock();
                        assert_eq!(guard[0], guard[1]);
                        guard[0] += 1;
                        if round % 16 == 0 {
                            thread::yield_now();
                        }
                        guard[1] += 1;
                    }
                });
            }
        });
        NUMBER.set(Some(4));
        assert_eq!(*mutex.lock(), [4 * ROUNDS; 2]);
    }

    /// Lets threads of the real table lock and unlock one mutex, over many steps in an
    /// order that looks random but is the same in every run. A plain list says who must
    /// have the mutex.
    #[test]
    fn the_thread_that_waits_longest_is_next() {
        const ROUNDS: usize = if cfg!(miri) { 500 } else { 20_000 };
        const THREADS: u64 = 6;
        let mut table = Table::new();
        assert_eq!(table.reserve_first().unwrap(), [0, 1]);
        table.add_running(0, 0);
        table.add_idle(1, 1);
        for number in 2..=THREADS {
            assert_eq!(table.reserve().unwrap(), number);
            table.add_ready(number, number);
        }
        let mut owner = Owner(None);
        let mut waiting = Waiting::new();
        // The first one has the mutex, and the others wait for it.
        let mut line = VecDeque::new();
        let mut running = 0;
        let mut seed = 1u64;
        let (mut handed_over, mut freed) = (0, 0);
        for _ in 0..ROUNDS {
            // A linear congruential generator, with the constants of MMIX.
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let asks = !line.contains(&running);
            assert!(asks || line[0] == running, "a thread runs that waits");
            // Threads unlock more often than they ask, so the mutex is also free at times.
            let acts = (seed >> 33) % 16 < if asks { 1 } else { 8 };
            if !acts {
                // The turn of the thread is over, with or without the mutex.
                if let Some((old, next)) = table.next_turn() {
                    assert_eq!(old, running);
                    running = next;
                }
            } else if asks {
                line.push_back(running);
                if owner.take(running) {
                    assert_eq!(line, [running]);
                } else {
                    let (old, next) = table.block(&mut waiting);
                    assert_eq!(old, running);
                    running = next;
                }
            } else {
                owner.pass_on(running, || table.wake_next(&mut waiting));
                assert_eq!(line.pop_front(), Some(running));
                match line.front() {
                    Some(_) => handed_over += 1,
                    None => freed += 1,
                }
            }
            // The owner is never blocked, so the idle thread never has to run.
            assert_ne!(running, 1);
            assert_eq!(owner.0, line.front().copied());
        }
        assert!(
            handed_over > ROUNDS / 100,
            "{handed_over} times handed over"
        );
        assert!(freed > ROUNDS / 100, "{freed} times freed");
    }
}
