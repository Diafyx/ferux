//! Ending a test run in QEMU, and checking what stopped a test kernel.
//!
//! QEMU's `isa-debug-exit` device stops QEMU when a value is written to its
//! I/O port. The exit status of QEMU is then `(value << 1) | 1`. `cargo xtask
//! test` adds the device at port `0xF4` with a size of one byte.
//!
//! Only test kernels use this module. It is behind the `qemu-exit` feature,
//! so the Ferux kernel itself does not contain it, and never writes to port
//! `0xF4`, which may belong to another device on real hardware.

use core::fmt::{self, Write};
use core::panic::PanicInfo;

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

/// Whether a panic is the report of a page fault with this error code and
/// this address in CR2.
///
/// If the error code says that the CPU was fetching an instruction, the
/// instruction pointer must have the same address.
pub fn is_page_fault(info: &PanicInfo<'_>, error_code: u64, address: u64) -> bool {
    reports_page_fault(&info.message(), error_code, address)
}

fn reports_page_fault(report: &dyn fmt::Display, error_code: u64, address: u64) -> bool {
    let mut actual = Start::new();
    let mut expected = Start::new();
    // `Start` never returns an error.
    let _ = write!(actual, "{report}");
    let _ = write!(
        expected,
        "CPU exception: page fault (vector 14), error code {error_code:#x}\n  \
         CR2={address:#018x}\n  \
         RIP="
    );
    // Bit 4: the CPU was fetching an instruction.
    if error_code & (1 << 4) != 0 {
        let _ = write!(expected, "{address:#018x} ");
    }
    actual.text().starts_with(expected.text())
}

/// Collects the start of a formatted text. The rest is dropped.
struct Start {
    bytes: [u8; 256],
    len: usize,
}

impl Start {
    const fn new() -> Self {
        Self {
            bytes: [0; 256],
            len: 0,
        }
    }

    fn text(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

impl Write for Start {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let free = &mut self.bytes[self.len..];
        let count = text.len().min(free.len());
        free[..count].copy_from_slice(&text.as_bytes()[..count]);
        self.len += count;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_fault_reports_are_recognized() {
        let report = "CPU exception: page fault (vector 14), error code 0x11\n  \
                      CR2=0xffffffff80012340\n  \
                      RIP=0xffffffff80012340 CS=0x0000000000000008 RFLAGS=0x0000000000000086";
        let address = 0xffff_ffff_8001_2340;
        assert!(reports_page_fault(&report, 0x11, address));
        assert!(!reports_page_fault(&report, 0x1, address));
        assert!(!reports_page_fault(&report, 0x11, address + 1));

        // The fetch was somewhere else.
        let other = report.replace("RIP=0xffffffff8001", "RIP=0xffffffff8002");
        assert!(!reports_page_fault(&other, 0x11, address));
        // For other accesses, the instruction may be anywhere.
        let write = other.replace("0x11", "0x3");
        assert!(reports_page_fault(&write, 0x3, address));

        assert!(!reports_page_fault(&"", 0x11, address));
        let opcode = "CPU exception: invalid opcode (vector 6)\n  RIP=0xffffffff80012340";
        assert!(!reports_page_fault(&opcode, 0x11, address));
    }

    #[test]
    fn long_reports_are_cut() {
        let mut start = Start::new();
        for _ in 0..100 {
            start.write_str("0123456789").unwrap();
        }
        assert_eq!(start.text().len(), 256);
        assert!(start.text().ends_with(b"012345"));
    }

    #[test]
    fn exit_statuses_follow_the_device() {
        assert_eq!(Outcome::Success.exit_status(), 33);
        assert_eq!(Outcome::Failure.exit_status(), 35);
    }
}
