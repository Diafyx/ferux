//! Test kernel: an unmapped guard page causes a page fault.
//!
//! Checks that the guard page is not among the constants, unmaps it, checks
//! that it is not mapped any more and that a second unmap is refused, then
//! reads the page. The panic handler checks that the report is a page fault
//! with the page's address in CR2, then reports the result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::fmt::{self, Write};
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU64, Ordering};

use ferux_core::cpu::{gdt, idt, trigger};
use ferux_core::paging::{self, Error, GuardPage};
use ferux_core::qemu::{self, Outcome};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

static GUARD: GuardPage = GuardPage::new();

/// The address that the page fault report must have in CR2, once the guard
/// page is unmapped. 0 before that.
static EXPECTED_CR2: AtomicU64 = AtomicU64::new(0);

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");

    let address = GUARD.address();
    // The linker puts constants below the code and variables above it. The
    // compiler may put two constants in the same memory, but never a constant
    // and a variable.
    let code = main as *const () as u64;
    info!("guard page: {address:#x}, code: {code:#x}");
    if address < code {
        error!("failed: the guard page is a variable");
        qemu::exit(Outcome::Failure);
    }
    info!("ok: the guard page is a variable");

    let before = paging::lookup(address);
    let first = paging::unmap_guard_page(&GUARD);
    let second = paging::unmap_guard_page(&GUARD);
    let after = paging::lookup(address);
    info!("first: {first:?}, second: {second:?}");
    info!("page before: {before:x?}, after: {after:x?}");

    if first != Ok(()) || second != Err(Error::NotMapped) {
        error!("failed: unmap once, then refused");
        qemu::exit(Outcome::Failure);
    }
    info!("ok: unmap once, then refused");
    if !matches!(before, Ok(Some(_))) || after != Ok(None) {
        error!("failed: lookup finds the page only before the unmap");
        qemu::exit(Outcome::Failure);
    }
    info!("ok: lookup finds the page only before the unmap");
    EXPECTED_CR2.store(address, Ordering::Relaxed);
    trigger::read_unmapped(address)
}

/// Collects formatted text in a fixed buffer. Text beyond the buffer is
/// dropped.
struct Buffer {
    bytes: [u8; 2048],
    len: usize,
}

impl Write for Buffer {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let end = (self.len + text.len()).min(self.bytes.len());
        let count = end - self.len;
        self.bytes[self.len..end].copy_from_slice(&text.as_bytes()[..count]);
        self.len = end;
        Ok(())
    }
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, |token, info| {
        log::report_panic(token, info);
        let expected = EXPECTED_CR2.load(Ordering::Relaxed);
        let mut buffer = Buffer {
            bytes: [0; 2048],
            len: 0,
        };
        let _ = write!(buffer, "{}", info.message());
        let message = core::str::from_utf8(&buffer.bytes[..buffer.len]).unwrap_or("");
        let mut cr2 = Buffer {
            bytes: [0; 2048],
            len: 0,
        };
        let _ = write!(cr2, "\n  CR2={expected:#018x}\n");
        let cr2 = core::str::from_utf8(&cr2.bytes[..cr2.len]).unwrap_or("?");
        let passed = expected != 0
            && message.starts_with("CPU exception: page fault (vector 14)")
            && message.contains(cr2);
        qemu::exit(if passed {
            Outcome::Success
        } else {
            Outcome::Failure
        })
    })
}
