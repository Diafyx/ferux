//! Test kernel: Ferux reuses the memory that the bootloader used.
//!
//! Adds that memory to the free frames, then takes every frame and overwrites
//! it. If anything still needed the old contents, it would break now. So the
//! kernel then checks the boot information and the page tables, starts the
//! timer, fills the screen, runs a breakpoint, and at the end panics on
//! purpose. Nothing may write to the frames in the meantime either. Logs each
//! check.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::fmt::{self, Write};
use core::panic::PanicInfo;

use ferux_core::boot::{self, MemoryKind};
use ferux_core::cpu::{self, gdt, idt, trigger};
use ferux_core::frames::{self, Counts, FRAME_SIZE, Frames, ReclaimError};
use ferux_core::paging::pages::{self, Guards};
use ferux_core::qemu::{self, Outcome};
use ferux_core::sync::SpinLock;
use ferux_core::{paging, stack, timer};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// The byte that fills every frame. As a page table entry, these bytes mean
/// "not present". As an address, they are not canonical, so using it faults.
/// As code, each one is a breakpoint.
const FILL: u8 = 0xcc;

/// Room for every frame of the 256 MiB that QEMU gives the machine.
const MAX_FRAMES: usize = 256 * 1024 * 1024 / FRAME_SIZE;

/// The allocated frames. A list on the heap would take frames itself, and the
/// stack is too small.
static HELD: SpinLock<[Option<Frames<'static>>; MAX_FRAMES]> =
    SpinLock::new([const { None }; MAX_FRAMES]);

/// Frames below this address are never handed out.
const LOWEST_ADDRESS: u64 = 1024 * 1024;

/// The number of timer ticks to wait for.
const TICKS: u64 = 3;

fn main() -> ! {
    let outputs = log::init();
    let on_old_gdt = frames::reclaim_bootloader_memory();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    stack::protect().expect("the kernel stack guard page is unmapped only once, here");
    frames::init().expect("the memory map has usable memory");
    let on_old_tables = frames::reclaim_bootloader_memory();
    paging::init().expect("the page tables are switched only once, here");
    // The timer maps a device page later, when no frame is free for its page
    // tables. The tables for this page stay, and the device page uses them.
    drop(pages::allocate(1, Guards::Around).expect("there is enough memory"));

    let old_boot_info = boot_info();
    let old_page_tables = page_tables();
    let before = frames::counts();
    let first = frames::reclaim_bootloader_memory();
    let after = frames::counts();
    let second = frames::reclaim_bootloader_memory();
    let expected = reclaimable_frames();
    info!("on the old GDT: {on_old_gdt:?}, on the old page tables: {on_old_tables:?}");
    info!("first: {first:?}, second: {second:?}, expected: {expected}");
    info!("before: {before:?}, after: {after:?}");

    let mut passed = true;
    let mut check = |name: &str, ok: bool| {
        if ok {
            info!("ok: {name}");
        } else {
            error!("failed: {name}");
            passed = false;
        }
    };
    check(
        "refused on the bootloader's GDT",
        on_old_gdt == Err(ReclaimError::BootloaderGdt),
    );
    check(
        "refused on the bootloader's page tables",
        on_old_tables == Err(ReclaimError::BootloaderPageTables),
    );
    check(
        "every reclaimable frame is reported",
        expected > 0 && first == Ok(expected),
    );
    let grown = Counts {
        free: before.free + expected,
        used: before.used,
    };
    check("the number of free frames grew by that", after == grown);
    check(
        "a second time is refused",
        second == Err(ReclaimError::AlreadyReclaimed) && frames::counts() == after,
    );

    let taken = take_every_frame();
    info!("{taken:?}");
    check("every free frame was allocated", taken.all == after.free);
    check(
        "the bootloader's frames are among them",
        taken.reclaimable == expected,
    );
    check("every frame was filled with zeros", taken.zeroed);

    check(
        "the boot information is the same",
        boot_info() == old_boot_info,
    );
    check(
        "the page tables are the same",
        page_tables() == old_page_tables,
    );

    // This also maps a device page, so it changes the page tables.
    timer::init(None).expect("the timer is started only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");
    while timer::ticks() < TICKS {
        cpu::wait_for_interrupt();
    }
    info!("ok: the timer ticks");

    // One more line than the screen has, so it scrolls.
    let (_, _, rows) = outputs.screen.expect("QEMU has a screen");
    for line in 0..=rows {
        info!("line {line}");
    }
    check(
        "the code continues after a breakpoint",
        trigger::breakpoint(),
    );
    check(
        "nothing else wrote to the frames",
        HELD.lock()[..taken.all]
            .iter()
            .flatten()
            .all(|frame| frame.bytes() == [FILL; FRAME_SIZE]),
    );

    if !passed {
        qemu::exit(Outcome::Failure);
    }
    info!("all checks passed");
    panic!("panic after the memory was reused");
}

/// The frames that [`take_every_frame`] got.
#[derive(Debug)]
struct Taken {
    /// The number of frames.
    all: usize,
    /// How many of them the bootloader used.
    reclaimable: usize,
    /// Whether every one was filled with zeros.
    zeroed: bool,
}

/// Allocates every free frame, overwrites it, and keeps it in [`HELD`].
fn take_every_frame() -> Taken {
    let mut taken = Taken {
        all: 0,
        reclaimable: 0,
        zeroed: true,
    };
    let mut held = HELD.lock();
    while let Ok(mut frame) = frames::allocate() {
        taken.reclaimable += usize::from(is_reclaimable(frame.physical_address()));
        taken.zeroed &= frame.bytes() == [0; FRAME_SIZE];
        frame.bytes_mut().fill(FILL);
        held[taken.all] = Some(frame);
        taken.all += 1;
    }
    taken
}

/// The addresses of each region that the bootloader used, from 1 MiB on.
/// Limine aligns these regions to frames.
fn reclaimable_regions() -> impl Iterator<Item = (u64, u64)> {
    boot::memory_map()
        .expect("Limine provides a memory map")
        .filter(|region| region.kind == MemoryKind::BootloaderReclaimable)
        .map(|region| {
            let end = region.base + region.length;
            (region.base.max(LOWEST_ADDRESS), end)
        })
}

/// Returns the number of frames that the allocator should get.
fn reclaimable_frames() -> usize {
    reclaimable_regions()
        .map(|(start, end)| end.saturating_sub(start))
        .sum::<u64>() as usize
        / FRAME_SIZE
}

/// Whether the bootloader used the frame at `address`.
fn is_reclaimable(address: u64) -> bool {
    reclaimable_regions().any(|(start, end)| start <= address && address < end)
}

/// A number that depends on every byte of the text written to it (FNV-1a).
struct Checksum(u64);

impl Checksum {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

impl Write for Checksum {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for byte in text.bytes() {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
        Ok(())
    }
}

/// Returns a checksum of everything that the bootloader reported.
fn boot_info() -> u64 {
    let mut sum = Checksum::new();
    let bootloader = boot::bootloader_info().expect("Limine reports its name and version");
    // Writing to a checksum cannot fail.
    let _ = write!(sum, "{} {} ", bootloader.name, bootloader.version);
    let (direct_map, loaded) = (boot::hhdm_offset(), boot::executable_address());
    let _ = write!(sum, "{direct_map:?} {loaded:?}");
    for region in boot::memory_map().expect("Limine provides a memory map") {
        let _ = write!(sum, " {region:?}");
    }
    sum.0
}

/// Returns a checksum of every page that the page tables map.
fn page_tables() -> u64 {
    let mut sum = Checksum::new();
    paging::for_each_page(|page| {
        let _ = write!(sum, "{page:?}");
    })
    .expect("the page tables can be read");
    sum.0
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
