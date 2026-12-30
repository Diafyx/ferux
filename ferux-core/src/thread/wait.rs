//! Waiting for an event without using CPU time.

#[cfg(target_os = "none")]
use super::scheduler;
#[cfg(target_os = "none")]
use super::table::Waiting;
#[cfg(target_os = "none")]
use crate::sync::SpinLock;

/// Threads that wait for the same event, such as a key press.
///
/// The queue does not know whether the event has happened. A thread waits until a
/// check of its own succeeds, and whoever causes the event wakes the queue after
/// that:
///
/// ```no_run
/// use ferux_core::sync::SpinLock;
/// use ferux_core::thread::WaitQueue;
///
/// static LETTER: SpinLock<Option<char>> = SpinLock::new(None);
/// static ARRIVED: WaitQueue = WaitQueue::new();
///
/// /// Called by an interrupt handler or another thread.
/// fn deliver(letter: char) {
///     *LETTER.lock() = Some(letter);
///     ARRIVED.wake_one();
/// }
/// ```
///
/// A thread then gets the letter with `ARRIVED.wait_until(|| LETTER.lock().take())`.
///
/// Host builds have queues too, but no thread ever waits there.
pub struct WaitQueue {
    #[cfg(target_os = "none")]
    waiting: SpinLock<Waiting>,
}

impl WaitQueue {
    /// A queue without threads.
    pub const fn new() -> Self {
        Self {
            #[cfg(target_os = "none")]
            waiting: SpinLock::new(Waiting::new()),
        }
    }

    /// Lets other threads run until `check` returns a value, and returns it.
    ///
    /// `check` runs once at the start and again each time that this thread is woken,
    /// always with interrupts off. An event cannot be missed between the check and
    /// the wait. `check` may take locks and may wake threads, but it must not wait.
    ///
    /// Another thread can run between the event and the check. So a woken thread may
    /// find that the event is over, and then it waits again, behind the others.
    ///
    /// # Panics
    ///
    /// Panics if threads are not started, or if the code may not wait (see
    /// [`cpu::may_wait`](crate::cpu::may_wait)): if a spin lock is held, if interrupts are
    /// off, or in a handler. This does not depend on what `check` would return, so a
    /// mistake shows up early. Also panics if `check` returns `None` and leaves a lock
    /// held.
    #[cfg(target_os = "none")]
    #[track_caller]
    pub fn wait_until<R>(&self, check: impl FnMut() -> Option<R>) -> R {
        scheduler::wait_until(&self.waiting, check)
    }

    /// Wakes the thread that waits longest. It gets its turn after all threads that
    /// are ready now. Returns whether there was one.
    ///
    /// The handlers of device interrupts may call this. It does not use the heap. The
    /// breakpoint function must not call it, because a breakpoint can stop code that
    /// holds the lock of the scheduler.
    pub fn wake_one(&self) -> bool {
        #[cfg(target_os = "none")]
        {
            scheduler::wake(&self.waiting, false)
        }
        #[cfg(not(target_os = "none"))]
        {
            false
        }
    }

    /// Does the same as [`wake_one`](Self::wake_one), and returns the number of the
    /// thread.
    pub(super) fn wake_next(&self) -> Option<u64> {
        #[cfg(target_os = "none")]
        {
            scheduler::wake_next(&self.waiting)
        }
        #[cfg(not(target_os = "none"))]
        {
            None
        }
    }

    /// Wakes all threads that wait now, the longest waiting first. Returns whether
    /// there was one. Otherwise it is like [`wake_one`](Self::wake_one).
    pub fn wake_all(&self) -> bool {
        #[cfg(target_os = "none")]
        {
            scheduler::wake(&self.waiting, true)
        }
        #[cfg(not(target_os = "none"))]
        {
            false
        }
    }
}

impl Default for WaitQueue {
    fn default() -> Self {
        Self::new()
    }
}
