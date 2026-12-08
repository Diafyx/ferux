//! Ending a test run in QEMU.
//!
//! QEMU's `isa-debug-exit` device stops QEMU when a value is written to its
//! I/O port. The exit status of QEMU is then `(value << 1) | 1`. `cargo xtask
//! test` adds the device at port `0xF4` with a size of one byte.
//!
//! Only test kernels use this module. It is behind the `qemu-exit` feature,
//! so the Ferux kernel itself does not contain it, and never writes to port
//! `0xF4`, which may belong to another device on real hardware.

use crate::{cpu, port};

/// The I/O port of the `isa-debug-exit` device.
const EXIT_PORT: u16 = 0xF4;

/// The result of a test kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Outcome {
    /// Every check passed. QEMU exits with status 33.
    Success = 0x10,
    /// A check failed. QEMU exits with status 35.
    Failure = 0x11,
}

impl Outcome {
    /// The exit status of QEMU for this outcome.
    pub const fn exit_status(self) -> i32 {
        ((self as i32) << 1) | 1
    }
}

/// Stops QEMU with the exit status for `outcome`. If there is no
/// `isa-debug-exit` device, the CPU core halts instead.
pub fn exit(outcome: Outcome) -> ! {
    // SAFETY: Test kernels run in QEMU, where `cargo xtask test` puts the
    // `isa-debug-exit` device at this port. The write makes QEMU exit and
    // does not touch memory. Nothing else in Ferux uses the port.
    unsafe { port::write_u8(EXIT_PORT, outcome as u8) };
    cpu::halt_forever()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_statuses_follow_the_device() {
        assert_eq!(Outcome::Success.exit_status(), 33);
        assert_eq!(Outcome::Failure.exit_status(), 35);
    }
}
