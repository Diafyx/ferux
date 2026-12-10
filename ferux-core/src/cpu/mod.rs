//! Instructions that control the CPU, and the CPU's own tables.

use core::arch::asm;

pub mod gdt;
pub mod idt;
#[cfg(feature = "exception-tests")]
pub mod trigger;

/// Disables interrupts on this CPU core.
pub fn disable_interrupts() {
    // SAFETY: `cli` only clears the interrupt flag. It does not read or write
    // memory or the stack, and the kernel runs in ring 0, where it is
    // allowed.
    unsafe { asm!("cli", options(nomem, nostack)) };
}

/// Stops the CPU core for good.
///
/// Interrupts are disabled first, so nothing wakes the core up again. The
/// loop only matters for a non-maskable interrupt, after which the core
/// stops again.
pub fn halt_forever() -> ! {
    loop {
        // SAFETY: `cli` clears the interrupt flag and `hlt` waits for the next
        // interrupt. Neither instruction reads or writes memory or the stack,
        // and the kernel runs in ring 0, where both are allowed.
        unsafe { asm!("cli", "hlt", options(nomem, nostack)) };
    }
}
