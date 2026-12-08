//! Support for the kernel's panic handler.
//!
//! A panic can happen while a lock is held, for example inside the log. The
//! panic report must still get out, so the handler has to take over locks
//! that are held. [`report_and_halt`] makes that sound:
//!
//! - It disables interrupts, so nothing else runs on this CPU core. Ferux
//!   runs on one core. Before Ferux starts other cores, this function must be
//!   changed to stop them first.
//! - It never returns, so the code that panicked, and every lock guard it
//!   holds, never runs again.
//! - The report is a plain `fn`, not a closure, so it cannot bring a lock
//!   guard with it.
//! - While the report runs, [`SpinLock::lock`](crate::sync::SpinLock::lock)
//!   halts instead of taking a lock, so the report cannot hold a normal guard
//!   next to a taken-over one. The report takes locks with
//!   [`SpinLock::lock_in_panic`](crate::sync::SpinLock::lock_in_panic), which
//!   needs the [`PanicToken`].

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::cpu;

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
/// If a panic happens while a report runs, the second panic halts at once,
/// without a report of its own.
pub fn report_and_halt(info: &PanicInfo<'_>, report: fn(&mut PanicToken, &PanicInfo<'_>)) -> ! {
    cpu::disable_interrupts();
    if PANICKING.swap(true, Ordering::AcqRel) {
        cpu::halt_forever();
    }
    report(&mut PanicToken { _private: () }, info);
    cpu::halt_forever()
}
