//! Test kernel: the modules have the right contents, and nothing changes them.
//!
//! The runner lets Limine load four files next to this kernel. Checks their
//! names, sizes and every byte, on Limine's page tables and on Ferux's own,
//! and that their pages are read-only. Then it takes and overwrites every
//! frame, with those that the bootloader used, and checks every byte again.
//! Logs each check, then reports the result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;

use ferux_core::boot::{self, Module};
use ferux_core::cpu::{gdt, idt};
use ferux_core::frames::{self, FRAME_SIZE, Frames};
use ferux_core::paging::{self, MappedPage};
use ferux_core::qemu::{self, Outcome};
use ferux_core::stack;
use ferux_core::sync::SpinLock;
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// The names and the sizes, in the order of `TEST_MODULES` in
/// `xtask/src/test.rs`.
const EXPECTED: [(&str, usize); 4] = [
    ("empty", 0),
    ("short.txt", SHORT.len()),
    ("pages", 3 * 4096 + 5),
    ("large", 4 * 1024 * 1024 + 1),
];

/// The contents of the second module. The others have [`pattern`].
const SHORT: &[u8] = b"A file that Limine loaded.\n";

/// Room for every frame of the 256 MiB that QEMU gives the machine.
const MAX_FRAMES: usize = 256 * 1024 * 1024 / FRAME_SIZE;

/// The allocated frames. The stack is too small for them.
static HELD: SpinLock<[Option<Frames<'static>>; MAX_FRAMES]> =
    SpinLock::new([const { None }; MAX_FRAMES]);

fn main() -> ! {
    log::init();
    let mut passed = true;
    let mut check = |name: &str, ok: bool| {
        if ok {
            info!("ok: {name}");
        } else {
            error!("failed: {name}");
            passed = false;
        }
    };

    let modules = || boot::modules().expect("Limine loaded the modules as the protocol says");
    for module in modules() {
        let address = module.contents.as_ptr();
        info!(
            "{}: {} bytes at {address:p}",
            module.name,
            module.contents.len()
        );
    }
    let found = modules().map(|module| (module.name, module.contents.len()));
    check("the names and the sizes are right", found.eq(EXPECTED));
    let are_right = || modules().all(|module| has_right_bytes(&module));
    check("every byte is right on Limine's page tables", are_right());

    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    stack::protect().expect("the stack guard pages are unmapped only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    check("every byte is right on Ferux's page tables", are_right());
    check(
        "every page is only for reading, and only for the kernel",
        modules().all(|module| {
            pages(&module).all(|page| !page.writable && !page.executable && !page.user)
        }),
    );
    let large = modules().last().expect("there are four modules");
    check(
        "the large module has a page of 2 MiB",
        pages(&large).any(|page| page.size == 2 * 1024 * 1024),
    );

    let reclaimed = frames::reclaim_bootloader_memory();
    check("the bootloader's memory is free", reclaimed.is_ok());
    let free = frames::counts().free;
    let taken = overwrite_every_frame();
    info!("{taken} frames");
    check("every free frame was overwritten", taken == free);
    let found = modules().map(|module| (module.name, module.contents.len()));
    check(
        "the names and the sizes are still right",
        found.eq(EXPECTED),
    );
    check("every byte is still right", are_right());

    qemu::exit(if passed {
        Outcome::Success
    } else {
        Outcome::Failure
    })
}

/// Whether the module has the bytes that `xtask` gave it.
fn has_right_bytes(module: &Module) -> bool {
    if module.name == "short.txt" {
        module.contents == SHORT
    } else {
        (0..)
            .zip(module.contents)
            .all(|(at, &byte)| byte == pattern(at))
    }
}

/// The byte at `at` in the large files. `xtask/src/test.rs` has the same
/// function.
fn pattern(at: u32) -> u8 {
    (at.wrapping_mul(0x9e37_79b1) >> 24) as u8
}

/// The pages of a module, as the CPU's page tables map them now.
fn pages(module: &Module) -> impl Iterator<Item = MappedPage> {
    module.contents.chunks(4096).map(|chunk| {
        paging::lookup(chunk.as_ptr() as u64)
            .expect("the page tables can be read")
            .expect("the module is mapped")
    })
}

/// Allocates every free frame, overwrites it and keeps it. Returns the number
/// of frames.
fn overwrite_every_frame() -> usize {
    let mut held = HELD.lock();
    let mut count = 0;
    while let Ok(mut frame) = frames::allocate() {
        frame.bytes_mut().fill(0xcc);
        held[count] = Some(frame);
        count += 1;
    }
    count
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, |token, info| {
        log::report_panic(token, info);
        qemu::exit(Outcome::Failure)
    })
}
