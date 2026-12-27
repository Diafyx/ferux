//! Test kernel: allocate every frame of physical memory.
//!
//! Takes every frame, writes to each one, checks the contents, and gives them
//! all back, twice. It does this on Ferux's own page tables, so it also shows
//! that the frames of the tables are not handed out. Also checks several
//! frames in a row, and that nothing works before the allocator is set up or
//! sets it up again. Logs each check, then reports the result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;

use ferux_core::boot::{self, MemoryKind};
use ferux_core::cpu::{gdt, idt};
use ferux_core::frames::{self, Counts, FRAME_SIZE, Frames, InitError, OutOfFrames};
use ferux_core::paging;
use ferux_core::qemu::{self, Outcome};
use ferux_core::sync::SpinLock;
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// Room for every frame of the 256 MiB that QEMU gives the machine.
const MAX_FRAMES: usize = 256 * 1024 * 1024 / FRAME_SIZE;

/// The allocated frames. A list on the heap would take frames itself, and the
/// stack is too small.
static HELD: SpinLock<[Option<Frames<'static>>; MAX_FRAMES]> =
    SpinLock::new([const { None }; MAX_FRAMES]);

const MIB: u64 = 1024 * 1024;

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");

    let early = frames::allocate();
    let first_init = frames::init();
    let second_init = frames::init();
    let before_tables = frames::counts();
    let page_tables = paging::init();
    let start = frames::counts();
    info!("first init: {first_init:?}, second init: {second_init:?}, {start:?}");
    info!("page tables: {page_tables:?}");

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
        "nothing can be allocated before init",
        matches!(early, Err(OutOfFrames)),
    );
    check("init succeeds", first_init == Ok(()));
    check(
        "a second init is refused",
        second_init == Err(InitError::AlreadyInitialized),
    );
    check("the page tables are switched", page_tables.is_ok());
    check(
        "only the page tables took frames",
        page_tables.is_ok_and(|summary| before_tables.free - start.free == summary.tables),
    );
    check(
        "the counts match the memory map",
        start.free > 0 && start.free + start.used == usable_frames(),
    );

    // The second round gets frames that the first one wrote to.
    for round in 1..=2 {
        info!("round {round}");
        let mut held = HELD.lock();
        let mut count = 0;
        let mut zeroed = true;
        let mut in_usable_memory = true;
        while let Ok(mut frame) = frames::allocate() {
            let address = frame.physical_address();
            zeroed &= frame.bytes() == [0; FRAME_SIZE];
            in_usable_memory &= is_usable(address);
            frame.bytes_mut().copy_from_slice(&pattern(address));
            held[count] = Some(frame);
            count += 1;
        }
        let full = frames::counts();
        info!("{count} frames allocated, {full:?}");
        check("every free frame was allocated", count == start.free);
        check(
            "no frame is left",
            full == Counts {
                free: 0,
                used: start.free + start.used,
            },
        );
        check("every frame was filled with zeros", zeroed);
        check("every frame is usable memory", in_usable_memory);
        // If two frames shared memory, the later pattern would have
        // overwritten the earlier one.
        check(
            "every frame keeps its own contents",
            held[..count]
                .iter()
                .flatten()
                .all(|frame| frame.bytes() == pattern(frame.physical_address())),
        );
        held[..count].fill_with(|| None);
        check("every frame was freed", frames::counts() == start);
    }

    // 2 MiB, which is the size of a large page.
    let run = frames::allocate_contiguous(512, 512);
    check(
        "512 frames in a row are aligned to 2 MiB",
        run.as_ref().is_ok_and(|run| {
            run.physical_address().is_multiple_of(2 * MIB) && run.bytes().len() == 512 * FRAME_SIZE
        }),
    );
    drop(run);
    check(
        "more frames in a row than there are is refused",
        matches!(
            frames::allocate_contiguous(start.free + 1, 1),
            Err(OutOfFrames)
        ),
    );
    check(
        "the counts are the same as at the start",
        frames::counts() == start,
    );

    qemu::exit(if passed {
        Outcome::Success
    } else {
        Outcome::Failure
    })
}

/// The contents for the frame at `address`, different for each frame: the
/// address at both ends, and one repeated byte in between.
fn pattern(address: u64) -> [u8; FRAME_SIZE] {
    let mut bytes = [(address / FRAME_SIZE as u64) as u8; FRAME_SIZE];
    bytes[..8].copy_from_slice(&address.to_le_bytes());
    bytes[FRAME_SIZE - 8..].copy_from_slice(&address.to_le_bytes());
    bytes
}

/// Returns the number of usable frames at or above 1 MiB. Limine aligns
/// usable regions to frames.
fn usable_frames() -> usize {
    boot::memory_map()
        .expect("Limine provides a memory map")
        .filter(|region| region.kind == MemoryKind::Usable)
        .map(|region| (region.base + region.length).saturating_sub(region.base.max(MIB)))
        .sum::<u64>() as usize
        / FRAME_SIZE
}

/// Whether the frame at `address` is at or above 1 MiB and in a usable region.
fn is_usable(address: u64) -> bool {
    let end = address + FRAME_SIZE as u64;
    address >= MIB
        && boot::memory_map()
            .expect("Limine provides a memory map")
            .any(|region| {
                region.kind == MemoryKind::Usable
                    && region.base <= address
                    && end <= region.base + region.length
            })
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, |token, info| {
        log::report_panic(token, info);
        qemu::exit(Outcome::Failure)
    })
}
