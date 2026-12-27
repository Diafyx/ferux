//! Test kernel: an unmapped guard page causes a page fault.
//!
//! Checks that the guard pages are not among the constants. Unmaps one of
//! them, and checks that a second unmap is refused. Then switches to Ferux's
//! own page tables, and checks that they leave the page out.
//!
//! Reads the other guard page, unmaps it, and reads it again. The CPU still
//! has the old translation in its TLB then, so the second read faults only if
//! the unmap removed it. The panic handler checks that the report is a page
//! fault with the page's address in CR2, then reports the result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU64, Ordering};

use ferux_core::cpu::{gdt, idt, target, trigger};
use ferux_core::frames;
use ferux_core::paging::{self, Error, GuardPage};
use ferux_core::qemu::{self, Outcome};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// Unmapped before the switch to Ferux's own page tables.
static BEFORE: GuardPage = GuardPage::new();

/// Unmapped after the switch.
static AFTER: GuardPage = GuardPage::new();

/// The address that the page fault report must have in CR2, once that page is
/// unmapped. 0 before that.
static EXPECTED_CR2: AtomicU64 = AtomicU64::new(0);

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");

    let (before, after) = (BEFORE.address(), AFTER.address());
    // The linker puts constants below the code and variables above it. The
    // compiler may put two constants in the same memory, but never a constant
    // and a variable.
    let code = main as *const () as u64;
    info!("guard pages: {before:#x} and {after:#x}, code: {code:#x}");
    check(
        "the guard pages are variables",
        before > code && after > code,
    );

    let first = paging::unmap_guard_page(&BEFORE);
    let second = paging::unmap_guard_page(&BEFORE);
    info!("first: {first:?}, second: {second:?}");
    check(
        "unmap once, then refused",
        first == Ok(()) && second == Err(Error::NotMapped),
    );

    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    check(
        "the new page tables leave the unmapped page out",
        paging::lookup(before) == Ok(None),
    );
    check(
        "the new page tables have the other guard page",
        matches!(paging::lookup(after), Ok(Some(_))),
    );

    // Nothing is logged between the two reads, because that could push the
    // translation out of the TLB.
    let value = target::read_guard_page(&AFTER);
    let unmapped = paging::unmap_guard_page(&AFTER);
    if value == 0 && unmapped == Ok(()) {
        EXPECTED_CR2.store(after, Ordering::Relaxed);
    }
    trigger::read_unmapped(after)
}

/// Logs the result of a check. If it failed, ends the test.
fn check(name: &str, ok: bool) {
    if !ok {
        error!("failed: {name}");
        qemu::exit(Outcome::Failure);
    }
    info!("ok: {name}");
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, |token, info| {
        log::report_panic(token, info);
        let expected = EXPECTED_CR2.load(Ordering::Relaxed);
        // Error code 0: a read of a page that is not mapped.
        let passed = expected != 0 && qemu::is_page_fault(info, 0x0, expected);
        qemu::exit(if passed {
            Outcome::Success
        } else {
            Outcome::Failure
        })
    })
}
