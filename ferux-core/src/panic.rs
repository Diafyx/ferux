//! Support for the kernel's panic handler.
//!
//! A panic can happen while a lock is held, for example inside the log. The
//! panic report must still get out, so it has to use values whose lock is
//! held. The code that holds the lock never runs again, but it still has
//! references to the value, and so may the panic message, which is formatted
//! while the report runs. A CPU exception can even stop that code in the
//! middle of a change to the value. These rules make the report sound:
//!
//! - The only locked values that the report can use are those behind a
//!   [`PanicLock`](crate::sync::PanicLock). That lock never gives out a
//!   `&mut` reference, only shared ones, and several shared references to one
//!   value may exist at the same time.
//! - The value of a `PanicLock` must be [`Sync`]. Such a value can be used by
//!   several threads at the same time, so it can also be used by a report
//!   while the stopped code is in the middle of a change. The compiler checks
//!   this rule.
//! - [`SpinLock`](crate::sync::SpinLock) does give out `&mut` references, so
//!   a report cannot use its value. While the report runs, taking any lock
//!   halts the CPU core. The report reaches the value of a `PanicLock` with
//!   [`PanicLock::get_in_panic`](crate::sync::PanicLock::get_in_panic), which
//!   needs the [`PanicToken`].
//!
//! [`report_and_halt`] disables interrupts for good, so nothing else runs on
//! this CPU core, also no other thread, and no other output gets into the report.
//! The report can call [`thread::current`](crate::thread::current), which takes no
//! lock, to say which thread panicked. Ferux runs on one core. Before Ferux starts
//! other cores, this function must be changed to stop them first.

use core::mem;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::cpu::{self, InterruptsOff};

/// Set when the first panic starts its report.
static PANICKING: AtomicBool = AtomicBool::new(false);

/// Proof that the code runs inside the panic report of [`report_and_halt`].
/// Only that function creates one.
pub struct PanicToken {
    _private: (),
}

impl PanicToken {
    /// A token for host tests, which never panic through `report_and_halt`.
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self { _private: () }
    }
}

/// Whether a panic report is running.
pub(crate) fn is_panicking() -> bool {
    PANICKING.load(Ordering::Acquire)
}

/// Runs `report` with a [`PanicToken`], then halts the CPU core for good. Call
/// it from the `#[panic_handler]`.
///
/// The handler must not take a lock before this call. The code that panicked
/// may hold it, and the CPU core would wait forever.
///
/// If a panic happens while a report runs, the second panic halts at once,
/// without a report of its own.
pub fn report_and_halt(info: &PanicInfo<'_>, report: fn(&mut PanicToken, &PanicInfo<'_>)) -> ! {
    cpu::disable_interrupts();
    if PANICKING.swap(true, Ordering::AcqRel) {
        cpu::halt_forever();
    }
    // The panic message can own a lock guard and drop it. This guard is never
    // dropped, so dropping another one never turns interrupts back on.
    mem::forget(InterruptsOff::new());
    report(&mut PanicToken { _private: () }, info);
    cpu::halt_forever()
}
