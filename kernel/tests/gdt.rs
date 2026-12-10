//! Test kernel: Ferux loads its own GDT and TSS.
//!
//! Checks that, after `gdt::init`, the GDT and the TSS are in the kernel
//! image instead of bootloader memory, that CS, SS and the task register hold
//! Ferux's selectors, and that a second `gdt::init` is refused. Logs each
//! check, then reports the result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;

use ferux_core::boot;
use ferux_core::cpu::gdt;
use ferux_core::qemu::{self, Outcome};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

fn main() -> ! {
    log::init();
    let image = boot::kernel_image();
    let before = gdt::active();
    let first = gdt::init();
    let after = gdt::active();
    let second = gdt::init();

    let checks = [
        (
            "the bootloader's GDT is outside the kernel image",
            !image.contains(&before.gdt),
        ),
        ("the first init succeeds", first.is_ok()),
        ("the GDT is in the kernel image", image.contains(&after.gdt)),
        (
            "the TSS is in the kernel image",
            after.tss.is_some_and(|tss| image.contains(&tss)),
        ),
        (
            "CS holds the kernel code selector",
            after.code_segment == gdt::KERNEL_CODE,
        ),
        (
            "SS holds the kernel data selector",
            after.stack_segment == gdt::KERNEL_DATA,
        ),
        ("TR holds the TSS selector", after.task_register == gdt::TSS),
        (
            "a second init is refused",
            second == Err(gdt::AlreadyLoaded),
        ),
    ];

    let mut passed = true;
    for (check, ok) in checks {
        if ok {
            info!("ok: {check}");
        } else {
            error!("failed: {check}");
            passed = false;
        }
    }
    info!("before: {before:x?}");
    info!("after: {after:x?}");
    qemu::exit(if passed {
        Outcome::Success
    } else {
        Outcome::Failure
    })
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, |token, info| {
        log::report_panic(token, info);
        qemu::exit(Outcome::Failure)
    })
}
