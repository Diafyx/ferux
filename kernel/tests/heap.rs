//! Test kernel: `Box`, `Vec` and `String` work on the kernel heap.
//!
//! Checks that nothing can be allocated before the frame allocator is set up,
//! that values keep their contents, that a list grows from a small block to
//! many pages and back, that freed memory is used again, and that running out
//! of memory is an error that the code can handle. The timer interrupts the
//! code until the last part, which holds a lock. Logs each check, then reports
//! the result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::hint::black_box;
use core::panic::PanicInfo;

use ferux_core::cpu::{self, gdt, idt};
use ferux_core::frames::{self, FRAME_SIZE};
use ferux_core::heap::{self, Usage};
use ferux_core::paging::{self, MappedPage, PAGE_SIZE};
use ferux_core::qemu::{self, Outcome};
use ferux_core::sync::SpinLock;
use ferux_core::timer;
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// More than the free frames of the 256 MiB that QEMU gives the machine.
const MAX_BLOCKS: usize = 256 * 1024 * 1024 / FRAME_SIZE;

/// The blocks that use up all memory. The list is not on the heap, because
/// there is no memory left for it to grow.
static HELD: SpinLock<[Option<Box<[u8]>>; MAX_BLOCKS]> =
    SpinLock::new([const { None }; MAX_BLOCKS]);

/// A type with a larger alignment than the heap supports.
#[repr(align(8192))]
struct TooAligned {
    _byte: u8,
}

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");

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
        "nothing can be allocated before there are frames",
        !can_allocate(16),
    );
    frames::init().expect("the memory map has usable memory");
    check(
        "large requests are refused before the switch of the page tables",
        !can_allocate(FRAME_SIZE + 1),
    );
    check("the heap starts empty", heap::usage() == Usage::default());
    let early = black_box(Box::new(7u64));
    paging::init().expect("the page tables are switched only once, here");
    timer::init(None).expect("the timer is started only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");
    check("a Box from before the switch keeps its value", *early == 7);
    drop(early);

    let number = black_box(Box::new(42u64));
    check("a Box keeps its value", *number == 42);
    check("a Box of 8 bytes uses 8 bytes", heap::usage().used == 8);
    drop(number);
    check("the memory of the Box is free", heap::usage().used == 0);

    let mut text = String::new();
    for word in ["safety", " ", "and", " ", "correctness"] {
        text.push_str(word);
    }
    check("a String grows", text == "safety and correctness");
    check(
        "format! works",
        format!("{text}: {}", 2 + 2) == "safety and correctness: 4",
    );
    drop(text);

    // Each part of the map is a small block, and all of them need many frames.
    // `collect` would first make one large list.
    let mut map = BTreeMap::new();
    for n in 0..5_000u32 {
        map.insert(n, n * 3);
    }
    check(
        "a map that needs many frames keeps its contents",
        (0..5_000u32).all(|n| map.get(&n) == Some(&(n * 3))),
    );
    check(
        "the map uses many frames",
        heap::usage().used > 10 * FRAME_SIZE,
    );
    drop(map);

    // The list moves from block to block, and then from pages to pages.
    let mut list = Vec::new();
    for n in 0..10_000u64 {
        list.push(n * n);
    }
    let squares = |list: &[u64]| list.iter().zip(0..).all(|(&value, n)| value == n * n);
    check("a list with many pages keeps its contents", squares(&list));
    let free = frames::counts().free;
    list.truncate(10);
    list.shrink_to_fit();
    check(
        "it still does when it moves back to a block",
        list.len() == 10 && squares(&list),
    );
    check("its pages are free again", frames::counts().free > free);
    drop(list);
    check("all memory is free again", heap::usage().used == 0);

    let first = Vec::<u8>::with_capacity(3 * FRAME_SIZE);
    let second = Vec::<u8>::with_capacity(3 * FRAME_SIZE);
    let guarded = |list: &Vec<u8>| {
        let start = black_box(list).as_ptr().addr() as u64;
        lookup(start).is_some_and(|page| page.writable && !page.executable)
            && lookup(start + 2 * PAGE_SIZE).is_some()
            && lookup(start - PAGE_SIZE).is_none()
            && lookup(start + 3 * PAGE_SIZE).is_none()
    };
    check(
        "large requests are not executable and have guard pages",
        guarded(&first) && guarded(&second),
    );
    drop((first, second));

    // Both sizes need three pages, so the list does not move. The heap only
    // makes a new pointer to the same pages.
    let mut bytes = Vec::with_capacity(2 * FRAME_SIZE + 1);
    bytes.resize(2 * FRAME_SIZE + 1, 7u8);
    let start = black_box(&bytes).as_ptr().addr();
    bytes.reserve_exact(FRAME_SIZE - 1);
    bytes.resize(3 * FRAME_SIZE, 7);
    check(
        "a list that still fits in its pages stays there",
        black_box(&bytes).as_ptr().addr() == start && bytes.iter().all(|&byte| byte == 7),
    );
    drop(bytes);

    // The first round may take new frames. After that, the same blocks and page
    // tables are used again.
    fill_and_free();
    let after_first = (heap::usage(), frames::counts());
    for _ in 0..20 {
        fill_and_free();
    }
    check(
        "repeated use takes no more memory",
        (heap::usage(), frames::counts()) == after_first,
    );

    check(
        "a request that is too large is an error",
        !can_allocate(isize::MAX as usize),
    );
    let mut too_aligned = Vec::<TooAligned>::new();
    let result = too_aligned.try_reserve(1);
    black_box(&too_aligned);
    check("an alignment above one frame is an error", result.is_err());

    // Without this, the code above may have been faster than the first tick.
    let ticks = timer::ticks();
    while timer::ticks() < ticks + 2 {
        cpu::wait_for_interrupt();
    }
    check("the heap works after an interrupt", can_allocate(16));

    let before = heap::usage();
    let mut held = HELD.lock();
    let mut count = 0usize;
    for slot in held.iter_mut() {
        let mut block = Vec::new();
        if block.try_reserve_exact(FRAME_SIZE).is_err() {
            break;
        }
        block.extend_from_slice(&contents(count));
        *slot = Some(block.into_boxed_slice());
        count += 1;
    }
    info!("{count} blocks of one frame, {:?}", heap::usage());
    check(
        "all memory is used up",
        count > 0 && count < MAX_BLOCKS && frames::counts().free == 0,
    );
    check(
        "every block keeps its contents",
        held[..count]
            .iter()
            .flatten()
            .enumerate()
            .all(|(n, block)| **block == contents(n)),
    );
    held[..count].fill_with(|| None);
    drop(held);
    check("every block was freed", heap::usage().used == before.used);
    check("the heap works again", can_allocate(FRAME_SIZE));

    qemu::exit(if passed {
        Outcome::Success
    } else {
        Outcome::Failure
    })
}

/// Whether the heap has memory for `size` bytes. Frees them again.
fn can_allocate(size: usize) -> bool {
    let mut bytes = Vec::<u8>::new();
    let result = bytes.try_reserve_exact(size);
    // Otherwise the compiler may leave the request out and assume that it
    // succeeds.
    black_box(&bytes);
    result.is_ok()
}

fn lookup(address: u64) -> Option<MappedPage> {
    paging::lookup(address).expect("the page tables can be read")
}

/// The contents of block `n`, different for each block.
fn contents(n: usize) -> [u8; FRAME_SIZE] {
    let mut bytes = [n as u8; FRAME_SIZE];
    bytes[..8].copy_from_slice(&n.to_le_bytes());
    bytes
}

/// Allocates blocks of many sizes and some pages, frees every second one,
/// allocates again, and frees all of them.
fn fill_and_free() {
    let block = |n: usize| Box::<[u8]>::from(&[n as u8; 5000][..1 + n * 37 % 5000]);
    let mut list: Vec<_> = (0..400).map(block).collect();
    for n in (0..list.len()).step_by(2) {
        list[n] = block(n * 7);
    }
    black_box(&list);
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, |token, info| {
        log::report_panic(token, info);
        qemu::exit(Outcome::Failure)
    })
}
