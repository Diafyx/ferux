//! Test kernel: a boot request from outside `ferux-core`.
//!
//! Limine finds requests by their ID, anywhere in the kernel image, and writes
//! an address into each one. This happens before the kernel starts, and the
//! compiler does not know about it. So a request in a crate without `unsafe`
//! code must have no effect. This one asks for the type of the firmware, which
//! Limine answers if it accepts the request. Logs what Limine wrote, then
//! reports the result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU64, Ordering};

use ferux_core::cpu::{gdt, idt};
use ferux_core::qemu::{self, Outcome};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// The layout of a request in the Limine boot protocol.
#[repr(C, align(8))]
struct Request {
    id: [u64; 4],
    revision: u64,
    response: AtomicU64,
}

#[used]
static FIRMWARE_TYPE: Request = Request {
    id: [
        0xc7b1_dd30_df4c_8b88,
        0x0a82_e883_a194_f07b,
        0x8c2f_75d9_0bef_28a8,
        0x7045_a468_8eac_00c3,
    ],
    revision: 0,
    response: AtomicU64::new(0),
};

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");

    let response = FIRMWARE_TYPE.response.load(Ordering::Relaxed);
    info!("response: {response:#x}");
    qemu::exit(if response == 0 {
        info!("ok: Limine ignored the request");
        Outcome::Success
    } else {
        error!("failed: Limine answered a request from outside ferux-core");
        Outcome::Failure
    })
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
