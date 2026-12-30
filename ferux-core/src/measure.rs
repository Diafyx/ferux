//! Measurements for test kernels: how long interrupts stay off, how long a context
//! switch takes, and how much of their stacks threads use.
//!
//! Only the Cargo feature `measurements` turns this on, and only the test kernels
//! enable it. The Ferux kernel has no code that measures.
//!
//! Times are in cycles of the time stamp counter. Ferux does not know its rate, and in
//! an emulator it also counts while the host does something else. So the times are for
//! reading and comparing. A test must not fail because one of them is large.

#![forbid(unsafe_code)]

use core::fmt;
use core::sync::atomic::{AtomicU64, Ordering};

#[cfg(target_os = "none")]
use crate::cpu::{time_stamp, without_interrupts};
#[cfg(target_os = "none")]
pub use crate::thread::stack_use::{StackUse, stack_use};

/// The times in which interrupts were off.
#[cfg(target_os = "none")]
static INTERRUPTS_OFF: Stopwatch = Stopwatch::new();

/// The times of the context switches.
#[cfg(target_os = "none")]
static SWITCHES: Stopwatch = Stopwatch::new();

/// Some measured times, in cycles of the time stamp counter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Times {
    /// How many times were measured. At least 1.
    pub count: u64,
    /// The shortest one.
    pub shortest: u64,
    /// The longest one.
    pub longest: u64,
    /// All of them together.
    pub total: u64,
}

impl fmt::Display for Times {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} times, {} cycles on average, {} to {}",
            self.count,
            self.total / self.count,
            self.shortest,
            self.longest
        )
    }
}

/// Returns the time now, to compare it with the measured ones.
#[cfg(target_os = "none")]
pub fn now() -> u64 {
    time_stamp()
}

/// Returns the times in which interrupts were off, since the last call of this
/// function. `None` if they were never off.
///
/// Each one starts when the running code turns interrupts off, or at the first Rust
/// code of a handler. It ends right before they come back on. If another thread
/// continues in between, that is still the same time. The time before interrupts were
/// turned on at boot does not count.
#[cfg(target_os = "none")]
pub fn take_interrupts_off() -> Option<Times> {
    without_interrupts(|| INTERRUPTS_OFF.take())
}

/// Returns the times of the context switches since the last call of this function.
/// `None` if there was none.
///
/// Each one starts before the registers of one thread are saved, and ends when the next
/// thread runs. The choice of the next thread does not count.
#[cfg(target_os = "none")]
pub fn take_switches() -> Option<Times> {
    without_interrupts(|| SWITCHES.take())
}

/// Call this right after interrupts went off. They must have been on before.
#[cfg(target_os = "none")]
pub(crate) fn interrupts_off() {
    INTERRUPTS_OFF.start(time_stamp());
}

/// Call this right before interrupts come on.
#[cfg(target_os = "none")]
pub(crate) fn interrupts_on() {
    INTERRUPTS_OFF.stop(time_stamp());
}

/// Call this right before a context switch, with interrupts off.
#[cfg(target_os = "none")]
pub(crate) fn switch_starts() {
    SWITCHES.start(time_stamp());
}

/// Call this first after a context switch, in the code that continues.
#[cfg(target_os = "none")]
pub(crate) fn switch_ends() {
    SWITCHES.stop(time_stamp());
}

/// Measures how long a handler keeps interrupts off, for as long as this exists. Does
/// nothing if they were off already in the code that the handler has stopped.
#[cfg(target_os = "none")]
pub(crate) struct HandlerTime {
    were_enabled: bool,
}

#[cfg(target_os = "none")]
impl HandlerTime {
    pub(crate) fn new(were_enabled: bool) -> Self {
        if were_enabled {
            interrupts_off();
        }
        Self { were_enabled }
    }
}

#[cfg(target_os = "none")]
impl Drop for HandlerTime {
    fn drop(&mut self) {
        if self.were_enabled {
            interrupts_on();
        }
    }
}

/// Adds up the times between [`start`](Self::start) and [`stop`](Self::stop).
///
/// Ferux has one CPU core, and it uses this only with interrupts off. So `Relaxed` is
/// enough.
struct Stopwatch {
    /// When the time began that is measured now. 0 if there is none.
    since: AtomicU64,
    count: AtomicU64,
    shortest: AtomicU64,
    longest: AtomicU64,
    total: AtomicU64,
}

impl Stopwatch {
    const fn new() -> Self {
        Self {
            since: AtomicU64::new(0),
            count: AtomicU64::new(0),
            shortest: AtomicU64::new(u64::MAX),
            longest: AtomicU64::new(0),
            total: AtomicU64::new(0),
        }
    }

    /// Starts to measure a time.
    ///
    /// # Panics
    ///
    /// Panics if the last one has not stopped. Then a call of [`stop`](Self::stop) is
    /// missing somewhere, and the result would be too long.
    fn start(&self, now: u64) {
        // 0 has a special meaning, and one cycle makes no difference.
        let last = self.since.swap(now.max(1), Ordering::Relaxed);
        assert!(last == 0, "a measured time has no end");
    }

    /// Ends the time that is measured now. Does nothing if there is none.
    fn stop(&self, now: u64) {
        let since = self.since.swap(0, Ordering::Relaxed);
        if since == 0 {
            return;
        }
        // The counter can go back if a virtual machine moves to another host.
        let time = now.saturating_sub(since);
        self.count.fetch_add(1, Ordering::Relaxed);
        self.shortest.fetch_min(time, Ordering::Relaxed);
        self.longest.fetch_max(time, Ordering::Relaxed);
        self.total.fetch_add(time, Ordering::Relaxed);
    }

    /// Returns all times that have ended, and forgets them. A time that is measured now
    /// goes on.
    fn take(&self) -> Option<Times> {
        let times = Times {
            count: self.count.swap(0, Ordering::Relaxed),
            shortest: self.shortest.swap(u64::MAX, Ordering::Relaxed),
            longest: self.longest.swap(0, Ordering::Relaxed),
            total: self.total.swap(0, Ordering::Relaxed),
        };
        (times.count > 0).then_some(times)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_added_up() {
        let watch = Stopwatch::new();
        assert_eq!(watch.take(), None);
        for (start, stop) in [(100, 130), (200, 210), (300, 350)] {
            watch.start(start);
            watch.stop(stop);
        }
        let times = Times {
            count: 3,
            shortest: 10,
            longest: 50,
            total: 90,
        };
        assert_eq!(watch.take(), Some(times));
        assert_eq!(watch.take(), None);
        assert_eq!(times.to_string(), "3 times, 30 cycles on average, 10 to 50");
    }

    #[test]
    fn a_time_goes_on_while_the_others_are_taken() {
        let watch = Stopwatch::new();
        watch.start(100);
        assert_eq!(watch.take(), None);
        watch.stop(107);
        assert_eq!(watch.take().map(|times| times.longest), Some(7));
    }

    #[test]
    fn an_end_without_a_start_does_not_count() {
        let watch = Stopwatch::new();
        watch.stop(100);
        assert_eq!(watch.take(), None);
    }

    #[test]
    fn a_counter_that_starts_at_0_or_goes_back_is_no_problem() {
        let watch = Stopwatch::new();
        watch.start(0);
        watch.stop(5);
        assert_eq!(watch.take().map(|times| times.longest), Some(4));
        watch.start(100);
        watch.stop(50);
        assert_eq!(watch.take().map(|times| times.longest), Some(0));
    }

    #[test]
    #[should_panic(expected = "a measured time has no end")]
    fn a_second_start_panics() {
        let watch = Stopwatch::new();
        watch.start(100);
        watch.start(200);
    }
}
