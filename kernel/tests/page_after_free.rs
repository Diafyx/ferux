//! Test kernel: kernel memory cannot be reached after it was given back.
//!
//! Writes to a page of kernel memory, gives it back, and reads its address
//! again. The CPU still has the old translation in its TLB then, so the read
//! faults only if the page was flushed. The panic handler checks that the
//! report is a page fault with the page's address in CR2, then reports the
//! result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU64, Ordering};

use ferux_core::cpu::{gdt, idt, trigger};
use ferux_core::paging::pages::{self, Guards};
use ferux_core::qemu::{self, Outcome};
use ferux_core::{frames, paging};
use kernel::{info, log};

ferux_core::entry_point!(main);

/// The address that the page fault report must have in CR2, once the page is
/// given back. 0 before that.
static EXPECTED_CR2: AtomicU64 = AtomicU64::new(0);

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");

    let mut page = pages::allocate(1, Guards::None).expect("there is enough memory");
    let address = page.address();
    info!("page: {address:#x}");

    // Nothing is logged after the first access, because that could push the
    // translation out of the TLB.
    page.bytes_mut().fill(1);
    drop(page);
    EXPECTED_CR2.store(address, Ordering::Relaxed);
    trigger::read_unmapped(address)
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
