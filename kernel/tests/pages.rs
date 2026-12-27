//! Test kernel: allocate kernel memory, use it, and give it back.
//!
//! Allocates pages while the free frames are scattered, and checks their
//! addresses, their access and their contents. Allocates and frees many times
//! without losing a frame, uses up all memory, and checks that an address that
//! is used again leads to its new frame. Logs each check, then reports the
//! result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;

use ferux_core::cpu::{gdt, idt};
use ferux_core::frames::{self, FRAME_SIZE};
use ferux_core::paging::pages::{self, Error, Guards, Pages};
use ferux_core::paging::{self, MappedPage, PAGE_SIZE};
use ferux_core::qemu::{self, Outcome};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// The number of pages in the range for kernel memory, which is 1 GiB large.
const RANGE_PAGES: usize = 1024 * 1024 * 1024 / FRAME_SIZE;

/// How often the test allocates and frees.
const ROUNDS: usize = 500;

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    let early = pages::allocate(1, Guards::None).map(|_| ());
    paging::init().expect("the page tables are switched only once, here");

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
        "nothing can be allocated before the switch",
        early == Err(Error::OutOfAddresses),
    );

    // Take 64 frames, which are in a row, and give every second one back. So
    // the next free frames are not in a row.
    let mut held = [(); 64].map(|()| frames::allocate().ok());
    held.iter_mut().step_by(2).for_each(|frame| *frame = None);
    let mut scattered = allocate(16, Guards::Around);
    let next = allocate(1, Guards::None);
    let last = allocate(1, Guards::None);
    let start = scattered.address();
    let end = start + 16 * PAGE_SIZE;
    info!("pages: {start:#x} to {end:#x}, then {:#x}", next.address());
    let mapped = [(); 16].map({
        let mut addresses = (start..end).step_by(PAGE_SIZE as usize);
        move |()| addresses.next().and_then(lookup)
    });
    check(
        "every page is writable, cached and not executable",
        mapped.iter().all(|page| {
            page.is_some_and(|page| {
                // PAT entry 0 is write-back.
                page.size == PAGE_SIZE
                    && page.writable
                    && !page.executable
                    && !page.user
                    && page.pat_entry == 0
            })
        }),
    );
    let physical = mapped.map(|page| page.map_or(0, |page| page.physical));
    check(
        "the frames are not in a row",
        physical
            .windows(2)
            .all(|pair| pair[1] != pair[0] + PAGE_SIZE),
    );
    check("the pages hold zeros", holds(&scattered, 0));
    for (value, page) in (1..).zip(scattered.bytes_mut().chunks_mut(FRAME_SIZE)) {
        page.fill(value);
    }
    check(
        "every page keeps its own contents",
        (1..)
            .zip(scattered.bytes().chunks(FRAME_SIZE))
            .all(|(value, page)| page == [value; FRAME_SIZE]),
    );
    check(
        "the guard pages are reserved and not mapped",
        lookup(start - PAGE_SIZE).is_none()
            && lookup(end).is_none()
            && next.address() == end + PAGE_SIZE,
    );
    check(
        "without guard pages, two requests are next to each other",
        last.address() == next.address() + PAGE_SIZE,
    );
    drop((held, scattered, next, last));

    // The page tables for these requests exist already.
    let before = frames::counts();
    let mut zeroed = true;
    for round in 0..ROUNDS {
        let guards = [Guards::None, Guards::Around][round % 2];
        let mut pages = allocate(1 + round % 100, guards);
        zeroed &= holds(&pages, 0);
        pages.bytes_mut().fill(0xff);
    }
    check("the pages held zeros in every round", zeroed);
    check("no frame was lost", frames::counts() == before);

    // Two addresses can share a frame if the CPU still has an old translation.
    // Nothing is logged in between, because that could push it out of the TLB.
    let mut old = allocate(1, Guards::None);
    old.bytes_mut().fill(0xaa);
    let address = old.address();
    let old_frame = lookup(address).map(|page| page.physical);
    drop(old);
    let frame = frames::allocate().expect("a frame is free");
    let mut new = allocate(1, Guards::None);
    let new_zeroed = holds(&new, 0);
    new.bytes_mut().fill(0xbb);
    let frame_zeroed = frame.bytes() == [0; FRAME_SIZE];
    check(
        "the same address and the old frame are in use again",
        new.address() == address && old_frame == Some(frame.physical_address()),
    );
    check(
        "the address leads to its new frame",
        new_zeroed && frame_zeroed,
    );
    drop((frame, new));

    // There is a frame for each page, but none for the page tables. So this
    // fails when almost all of the pages are mapped.
    let all = pages::allocate(before.free, Guards::None).map(|_| ());
    let left = frames::counts().free;
    info!("free frames: {} before, {left} after", before.free);
    check(
        "all free memory is too much",
        all == Err(Error::OutOfFrames),
    );
    check(
        "only page tables stay after the failure",
        left < before.free && before.free - left <= before.free.div_ceil(512),
    );
    let most = pages::allocate(left - 1, Guards::None);
    check(
        "with these page tables, all but one of the frames can be used",
        most.is_ok() && frames::counts().free == 1,
    );
    check(
        "then two more pages are refused",
        pages::allocate(2, Guards::None).map(|_| ()) == Err(Error::OutOfFrames),
    );
    drop(most);
    check(
        "all frames are back at the end",
        frames::counts().free == left,
    );

    for (name, count, guards) in [
        ("more pages than addresses", RANGE_PAGES + 1, Guards::None),
        ("no room for guard pages", RANGE_PAGES - 1, Guards::Around),
        ("the largest number", usize::MAX, Guards::Around),
    ] {
        let result = pages::allocate(count, guards).map(|_| ());
        check(name, result == Err(Error::OutOfAddresses));
    }

    qemu::exit(if passed {
        Outcome::Success
    } else {
        Outcome::Failure
    })
}

fn allocate(count: usize, guards: Guards) -> Pages {
    pages::allocate(count, guards).expect("there is enough memory")
}

/// Whether every byte of the pages is `value`.
fn holds(pages: &Pages, value: u8) -> bool {
    pages
        .bytes()
        .chunks(FRAME_SIZE)
        .all(|page| page == [value; FRAME_SIZE])
}

fn lookup(address: u64) -> Option<MappedPage> {
    paging::lookup(address).expect("the page tables can be read")
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, |token, info| {
        log::report_panic(token, info);
        qemu::exit(Outcome::Failure)
    })
}
