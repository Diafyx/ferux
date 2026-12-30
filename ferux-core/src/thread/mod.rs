//! Kernel threads and the scheduler.
//!
//! A *thread* is a piece of code with a stack of its own, so it can be paused and
//! continued later. The *scheduler* gives each thread its turn on the CPU core, in
//! a fixed order (*round robin*): a thread whose turn is over waits behind all
//! others. A turn is over when the thread calls `yield_now`, when it waits, when it
//! ends, or after two ticks of the timer (*preemption*).
//!
//! A thread that waits for an event is in a [`WaitQueue`] and gets no turn until it
//! is woken. A thread can also sleep for some time. If no thread is ready, the *idle
//! thread* lets the CPU core sleep.
//!
//! - `init` starts threads. The code that calls it becomes the thread "main".
//! - [`spawn`] starts a thread, and returns a [`JoinHandle`] to wait for its end.
//! - `yield_now` lets the next thread run.
//! - `sleep` lets other threads run for some time.
//! - [`current`] says which thread runs.
//! - A [`Mutex`](crate::sync::Mutex) is a lock that a thread may hold for long.
//! - `tick` and `preempt` are for the handlers of device interrupts.
//!
//! `table` decides the order. `scheduler` connects it with the memory of the
//! threads. `context` pauses one thread and continues another one, and `stack`
//! gives each thread its stack.
//!
//! Host builds have [`spawn`], so that its examples can be compiled in tests, but
//! threads never start there.

#[cfg(any(target_os = "none", test))]
mod closure;
#[cfg(any(target_os = "none", test))]
mod context;
mod join;
pub(crate) mod mutex;
mod name;
#[cfg(any(target_os = "none", test))]
mod result;
#[cfg(target_os = "none")]
mod scheduler;
#[cfg(target_os = "none")]
mod stack;
#[cfg(any(all(feature = "measurements", target_os = "none"), test))]
pub(crate) mod stack_use;
#[cfg(any(all(feature = "thread-tests", target_os = "none"), test))]
pub mod switch_test;
#[cfg(any(target_os = "none", test))]
mod table;
mod wait;

use core::fmt;
#[cfg(target_os = "none")]
use core::time::Duration;

pub use join::JoinHandle;
use name::Name;
pub use wait::WaitQueue;

/// Why [`init`] did not start threads.
#[cfg(target_os = "none")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitError {
    /// [`init`] succeeded before.
    AlreadyInitialized,
    /// [`paging::init`](crate::paging::init) has not run yet. Stacks need the
    /// memory that it sets up.
    PageTablesNotSwitched,
    /// The code does not run on the kernel stack, which the main thread keeps.
    NotOnKernelStack,
    /// There is not enough memory.
    OutOfMemory,
}

/// Why [`spawn`] did not start a thread. The closure was dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpawnError {
    /// `init` has not started threads yet.
    NotStarted,
    /// There is not enough memory, or no room for one more stack.
    OutOfMemory,
}

/// The number and the name of a thread.
///
/// It is shown as in `3 "worker"`. Special characters in the name are escaped, so
/// the text is always one line.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Thread {
    number: u64,
    name: Name,
}

impl Thread {
    /// The number of the thread. The main thread is 0. A number is never used
    /// again, also not after the thread has ended.
    pub fn number(&self) -> u64 {
        self.number
    }

    /// The name of the thread, as [`spawn`] has stored it.
    pub fn name(&self) -> &str {
        self.name.as_str()
    }
}

impl fmt::Display for Thread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {:?}", self.number, self.name())
    }
}

/// Starts threads. Call it once, at boot, after
/// [`paging::init`](crate::paging::init).
///
/// The code that calls it becomes the thread "main", with the number 0. It goes on
/// as before, on the kernel stack, and never ends. This also adds the idle thread,
/// with the number 1.
///
/// From now on, the timer can pause a thread between any two instructions, unless
/// interrupts are off. Without a timer, a thread runs until it yields, waits or
/// ends.
///
/// On an error, nothing changed.
#[cfg(target_os = "none")]
pub fn init() -> Result<(), InitError> {
    scheduler::init()
}

/// Starts a thread that runs `main`, and returns a handle. With the handle, another
/// thread can wait for the end and get the value that `main` returns. If the handle
/// is dropped, the thread runs on.
///
/// The thread gets its first turn after all threads that are ready now. It starts
/// with interrupts on. If the timer pauses the caller, the new thread can run before
/// this returns.
///
/// The thread ends when `main` returns. The idle thread frees its memory, or the
/// next call of `spawn` if that comes first. Nothing can end a thread from outside.
///
/// The name is copied. If it is longer than 32 bytes, it is cut after the last
/// whole character that fits.
///
/// The stack has 64 KiB, and `main` is on it while it runs. A panic in any thread
/// stops the kernel.
///
/// On an error, `main` is dropped before this returns, and no memory is lost.
/// Like everything that needs the heap, this panics in the handler of a device
/// interrupt, and must not be called in the breakpoint function.
///
/// # Which closures are allowed
///
/// The closure and its values move to another thread, and the caller may end
/// first. So the closure must be [`Send`] and must not borrow from the caller:
///
/// ```
/// use ferux_core::sync::SpinLock;
/// use ferux_core::thread::{self, SpawnError};
///
/// static TOTAL: SpinLock<u32> = SpinLock::new(0);
/// let number = Box::new(42);
/// let result = thread::spawn("adder", move || *TOTAL.lock() += *number);
/// // This example runs on the host, where threads never start.
/// assert_eq!(result.err(), Some(SpawnError::NotStarted));
/// ```
///
/// Without `move`, the closure only borrows the value, so this does not compile:
///
/// ```compile_fail
/// use ferux_core::sync::SpinLock;
/// use ferux_core::thread;
///
/// static TOTAL: SpinLock<u32> = SpinLock::new(0);
/// let number = Box::new(42);
/// let result = thread::spawn("adder", || *TOTAL.lock() += *number);
/// ```
///
/// The guard of a lock must be dropped by the thread that took the lock, so this
/// does not compile:
///
/// ```compile_fail
/// use ferux_core::sync::SpinLock;
/// use ferux_core::thread;
///
/// static TOTAL: SpinLock<u32> = SpinLock::new(0);
/// let mut total = TOTAL.lock();
/// let result = thread::spawn("adder", move || *total += 42);
/// ```
///
/// An `Rc` counts its owners without protection from other threads, so all of them
/// must stay in one thread. This does not compile either:
///
/// ```compile_fail
/// use std::rc::Rc;
///
/// use ferux_core::sync::SpinLock;
/// use ferux_core::thread;
///
/// static TOTAL: SpinLock<u32> = SpinLock::new(0);
/// let number = Rc::new(42);
/// let result = thread::spawn("adder", move || *TOTAL.lock() += *number);
/// ```
pub fn spawn<F, T>(name: &str, main: F) -> Result<JoinHandle<T>, SpawnError>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    #[cfg(target_os = "none")]
    {
        join::spawn(name, main)
    }
    #[cfg(not(target_os = "none"))]
    {
        let _ = name;
        drop(main);
        Err(SpawnError::NotStarted)
    }
}

/// Lets the next thread run. Returns when all threads that are ready now had a
/// turn. If no other thread is ready, or threads are not started, it returns at
/// once.
///
/// # Panics
///
/// Panics if the code may not wait (see [`cpu::may_wait`](crate::cpu::may_wait)):
/// if a spin lock is held, if interrupts are off, or in a handler. This does not depend
/// on whether another thread is ready, so a mistake shows up early.
#[cfg(target_os = "none")]
#[track_caller]
pub fn yield_now() {
    scheduler::yield_now();
}

/// Lets other threads run for at least `duration`, and then returns. This thread
/// uses no CPU time meanwhile.
///
/// The time is counted in ticks of the timer, about 10 ms each. It is rounded up, and
/// one more tick is added, because a part of the current one has already passed. So a
/// sleep takes up to two ticks longer than `duration`. Then the thread is ready again,
/// behind all threads that were ready before. Lost ticks make it even longer, see
/// [`timer::uptime`](crate::timer::uptime).
///
/// A duration of zero does not wait for a tick. It only lets the next thread run, like
/// [`yield_now`].
///
/// If the timer gives no ticks, the sleep never ends, see
/// [`timer::wait_for_tick`](crate::timer::wait_for_tick).
///
/// # Panics
///
/// Panics if threads are not started, or if the code may not wait (see
/// [`cpu::may_wait`](crate::cpu::may_wait)): if a spin lock is held, if interrupts are
/// off, or in a handler. This does not depend on the duration, so a mistake shows up
/// early.
#[cfg(target_os = "none")]
#[track_caller]
pub fn sleep(duration: Duration) {
    scheduler::sleep(duration);
}

/// Lets other threads run until the next tick of the timer. Call it only if threads
/// are started and ticks arrive.
///
/// # Panics
///
/// Panics if the code may not wait, like [`sleep`].
#[cfg(target_os = "none")]
#[track_caller]
pub(crate) fn sleep_until_next_tick() {
    scheduler::sleep_ticks(1);
}

/// Counts a tick of the timer in the turn of the running thread, and wakes the
/// threads whose sleep is over. `now` is the number of ticks so far. The handler of
/// the timer calls it. It never switches threads, that is done in [`preempt`].
///
/// The scheduler does not know which timer sends the ticks.
pub(crate) fn tick(now: u64) {
    #[cfg(target_os = "none")]
    scheduler::tick(now);
    #[cfg(not(target_os = "none"))]
    let _ = now;
}

/// Lets the next thread run if the turn of the running one is over and another one
/// is ready. Returns when it is the turn of this thread again, or at once.
///
/// Only `switch_point` in `cpu` calls it, at the end of a device interrupt. At that
/// point, the interrupted code holds no lock, no handler counts as running,
/// and the interrupt controller can already send the next interrupt.
pub(crate) fn preempt() {
    #[cfg(target_os = "none")]
    scheduler::preempt();
}

/// Waits for good. Other threads go on.
///
/// # Panics
///
/// Panics in the same cases as [`WaitQueue::wait_until`].
#[cfg(target_os = "none")]
#[track_caller]
pub fn wait_forever() -> ! {
    // Nothing wakes this queue.
    match WaitQueue::new().wait_until(|| None::<core::convert::Infallible>) {}
}

/// Returns the thread that runs, or `None` if threads are not started. In an
/// interrupt handler, this is the thread that was interrupted.
///
/// It takes no lock, so a panic report can use it.
pub fn current() -> Option<Thread> {
    #[cfg(target_os = "none")]
    {
        scheduler::current()
    }
    #[cfg(not(target_os = "none"))]
    {
        None
    }
}

/// Returns the address of the guard page below the stack of the running thread.
/// `None` for the main thread, which has the kernel stack, and if threads are not
/// started.
pub(crate) fn guard_page() -> Option<u64> {
    #[cfg(target_os = "none")]
    {
        scheduler::guard_page()
    }
    #[cfg(not(target_os = "none"))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thread_is_shown_in_one_line() {
        let thread = |number, name| Thread {
            number,
            name: Name::new(name),
        };
        assert_eq!(thread(0, "main").to_string(), r#"0 "main""#);
        assert_eq!(thread(7, "a\nb \"c\"").to_string(), r#"7 "a\nb \"c\"""#);
        assert_eq!(thread(3, "worker").name(), "worker");
    }
}
