//! x86 I/O port access.
//!
//! I/O ports are a separate address space for device registers, reached with
//! the `in` and `out` instructions. Writing to a port can change how a device
//! behaves, so these functions are `unsafe` and private to the trusted core.
//! Each driver owns its ports and wraps them in a safe interface.

use core::arch::asm;

/// Writes one byte to an I/O port.
///
/// # Safety
///
/// The caller must own the port, so no other code uses it at the same time,
/// and the write must not break memory safety. For example, the port must not
/// start a device's direct memory access to memory that Rust code uses.
pub unsafe fn write_u8(port: u16, value: u8) {
    // SAFETY: `out` only writes to the I/O port, not to memory or the stack.
    // The caller guarantees that the write to this port is allowed and sound.
    unsafe {
        asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack, preserves_flags))
    };
}

/// Reads one byte from an I/O port.
///
/// # Safety
///
/// The caller must own the port, so no other code uses it at the same time.
/// Reading some device registers changes the device's state, so the read must
/// not break memory safety either.
pub unsafe fn read_u8(port: u16) -> u8 {
    let value: u8;
    // SAFETY: `in` only reads from the I/O port into a register, not from
    // memory or the stack. The caller guarantees that reading this port is
    // allowed and sound.
    unsafe {
        asm!("in al, dx", out("al") value, in("dx") port, options(nomem, nostack, preserves_flags))
    };
    value
}
