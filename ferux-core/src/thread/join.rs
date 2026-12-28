//! Waiting for the end of a thread, and getting its result.

#![forbid(unsafe_code)]

use core::fmt;
#[cfg(not(target_os = "none"))]
use core::marker::PhantomData;

#[cfg(target_os = "none")]
use super::{SpawnError, result::Share, scheduler, table::Id};

/// The right to wait for the end of a thread, from [`spawn`](super::spawn). `T` is
/// the type of the value that the closure of the thread returns.
///
/// If the handle is dropped, the thread runs on, and its result is dropped at the
/// end.
///
/// On the host, threads never start, so there is no value of this type.
pub struct JoinHandle<T> {
    #[cfg(target_os = "none")]
    id: Id,
    #[cfg(target_os = "none")]
    result: Share<T>,
    #[cfg(not(target_os = "none"))]
    never: core::convert::Infallible,
    #[cfg(not(target_os = "none"))]
    _result: PhantomData<T>,
}

impl<T> JoinHandle<T> {
    /// The number of the thread, see [`Thread::number`](super::Thread::number).
    pub fn number(&self) -> u64 {
        #[cfg(target_os = "none")]
        {
            self.id.number
        }
        #[cfg(not(target_os = "none"))]
        match self.never {}
    }

    /// Lets other threads run until the thread has ended, and returns its result. If
    /// it has ended already, this returns at once.
    ///
    /// Nothing notices two threads that wait for the end of each other. Both then
    /// wait for good.
    ///
    /// # Panics
    ///
    /// Panics if the code may not wait (see
    /// [`cpu::may_wait`](crate::cpu::may_wait)), also if the thread has ended already,
    /// or if the thread waits for its own end.
    #[cfg(target_os = "none")]
    #[track_caller]
    pub fn join(self) -> T {
        scheduler::wait_for_end(self.id);
        let result = self.result.take();
        result.expect("a thread leaves its result before it ends")
    }
}

impl<T> fmt::Debug for JoinHandle<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JoinHandle")
            .field("number", &self.number())
            .finish()
    }
}

/// Starts a thread. See [`spawn`](super::spawn).
#[cfg(target_os = "none")]
pub(super) fn spawn<F, T>(name: &str, main: F) -> Result<JoinHandle<T>, SpawnError>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let [mine, result] = Share::pair().ok_or(SpawnError::OutOfMemory)?;
    // The thread gives up its share at the end of the closure. So if nobody has the
    // handle any more, the result is dropped there, by code that may still wait.
    let id = scheduler::spawn(name, move || mine.put(main()))?;
    Ok(JoinHandle { id, result })
}
