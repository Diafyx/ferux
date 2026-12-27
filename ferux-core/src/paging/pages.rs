//! Kernel memory: pages that are in a row for the kernel, while their frames
//! can be anywhere.
//!
//! [`allocate`] takes free addresses in a range for kernel memory, takes a
//! frame for each page, and maps it as writable and not executable. The memory
//! is a [`Pages`] value with one owner. Dropping it unmaps the pages, and gives
//! the frames and the addresses back.
//!
//! Nothing can be allocated before [`paging::init`](super::init), which sets up
//! the range.
//!
//! These functions need no heap, and they work with interrupts on and off.
//! Handlers of exceptions and of non-maskable interrupts must not call them, and
//! must not drop a [`Pages`] value. They can stop the code that holds one of the
//! locks, and would then wait for that lock forever. Other interrupts cannot,
//! because they are off while a lock is held.

use core::ptr::{self, NonNull};
use core::slice;

use super::range::{Machine, PageRange, Region};
use super::space::KERNEL_PAGES;
use super::{DirectMapTables, EDITS, PAGE_SIZE};
use crate::bitmap;
use crate::frames::{self, FrameAllocator};

pub use super::range::{Error, Guards};

/// The number of pages in the range.
const RANGE_PAGES: u64 = (KERNEL_PAGES.end - KERNEL_PAGES.start) / PAGE_SIZE;

/// The size of the bitmap for the range.
const WORDS: usize = bitmap::words_for(RANGE_PAGES as usize);

/// The range for kernel memory.
static RANGE: PageRange<Kernel, WORDS> = PageRange::new(Kernel);

/// The page tables that the CPU uses, and the frame allocator of the kernel.
struct Kernel;

// SAFETY:
// - `KERNEL_PAGES` starts at the start of a page.
// - `DirectMapTables::active` returns the tables that the CPU uses. The `EDITS`
//   lock is held while `f` runs, so nothing else changes them.
// - `frames` always returns the only allocator of the kernel. The tables reach
//   its frames through the direct map, which has all of its memory.
unsafe impl Machine for Kernel {
    const START: u64 = KERNEL_PAGES.start;

    type Tables = DirectMapTables;

    fn with_tables<R>(&self, f: impl FnOnce(&mut DirectMapTables, u64) -> R) -> R {
        let edits = EDITS.lock();
        let (mut tables, root) =
            DirectMapTables::active(&edits).expect("Ferux's own page tables are active");
        f(&mut tables, root)
    }

    fn frames(&self) -> &FrameAllocator {
        &frames::ALLOCATOR
    }
}

/// Makes the addresses of the range free. Only `paging::init` calls it, once,
/// after the switch to the page tables that have a table for the range.
pub(super) fn open() {
    RANGE.open();
}

/// Allocates `count` pages in a row, filled with zeros.
///
/// If there is not enough memory, nothing is allocated. Page tables that were
/// added for the request stay, and later requests use them.
///
/// # Panics
///
/// If `count` is 0.
pub fn allocate(count: usize, guards: Guards) -> Result<Pages, Error> {
    RANGE.allocate(count, guards).map(|region| Pages { region })
}

/// Maps one page of device registers, and returns its address. The page stays
/// for the rest of the run.
///
/// # Safety
///
/// `physical` must be the address of a page that is not memory which Rust code
/// uses, and that the direct map does not have.
pub(super) unsafe fn map_device(physical: u64) -> Result<u64, Error> {
    // SAFETY: The caller guarantees the same conditions.
    unsafe { RANGE.map_device(physical) }
}

/// Pages of kernel memory, with one owner.
///
/// Dropping the value unmaps the pages and gives the memory back. Passing it to
/// [`core::mem::forget`] keeps them for the rest of the run.
///
/// The contents can be used only while the value exists, because
/// [`bytes`](Self::bytes) and [`bytes_mut`](Self::bytes_mut) borrow it.
#[must_use = "dropping the pages gives them back at once"]
pub struct Pages {
    region: Region<'static, Kernel, WORDS>,
}

impl Pages {
    /// The address of the first page.
    pub fn address(&self) -> u64 {
        self.region.address()
    }

    /// The number of pages, without the guard pages.
    pub fn count(&self) -> usize {
        self.region.count()
    }

    /// The contents of the pages.
    pub fn bytes(&self) -> &[u8] {
        let start = ptr::with_exposed_provenance(self.address() as usize);
        // SAFETY:
        // - The region mapped all of these pages, readable, and unmaps them
        //   only when it is dropped. The slice borrows `self`, so that cannot
        //   happen while the slice is in use.
        // - Each page leads to a frame that the frame allocator filled with
        //   zeros, and the caller of `from_raw` guarantees that every byte
        //   still has a value. The page table entry is the only owner of the
        //   frame, so nothing uses it at its address in the direct map. The
        //   compiler finishes the zeros before the entry is written (see
        //   `DirectMapTables`).
        // - The pages are not part of a Rust variable, so a pointer made from
        //   their address may access them.
        // - Nothing writes to the pages while `self` is borrowed. The range is
        //   shorter than `isize::MAX` bytes.
        unsafe { slice::from_raw_parts(start, self.len()) }
    }

    /// The contents of the pages, to change them.
    pub fn bytes_mut(&mut self) -> &mut [u8] {
        let start = ptr::with_exposed_provenance_mut(self.address() as usize);
        // SAFETY: As for `bytes`, and the pages are writable. While the slice is
        // in use, `self` is borrowed mutably, so nothing else reads or writes
        // them.
        unsafe { slice::from_raw_parts_mut(start, self.len()) }
    }

    /// The length in bytes.
    fn len(&self) -> usize {
        self.count() * PAGE_SIZE as usize
    }

    /// Gives up the owner without unmapping the pages, and returns the start of
    /// their memory. [`Pages::from_raw`] makes an owner again. Without it, the
    /// pages stay for the rest of the run.
    pub fn into_raw(self) -> NonNull<u8> {
        let start = ptr::with_exposed_provenance_mut(self.region.into_raw() as usize);
        NonNull::new(start).expect("no kernel memory is at address 0")
    }

    /// Makes an owner for the pages at `address`, which [`Pages::into_raw`]
    /// returned. It takes an address and not a pointer, because it needs no
    /// right to access the memory.
    ///
    /// # Panics
    ///
    /// If the address is not the start of a page of kernel memory.
    ///
    /// # Safety
    ///
    /// - `address` must be that of a pointer from `into_raw`, and `count` and
    ///   `guards` must be those of the pages when they were allocated.
    /// - It may be called only once for each call of `into_raw`.
    /// - No reference to the memory may be in use, and no pointer may be used
    ///   for it any more, except those from the new owner.
    /// - Every byte must be initialized, unless the new owner is only dropped.
    pub unsafe fn from_raw(address: u64, count: usize, guards: Guards) -> Self {
        Self {
            // SAFETY: The caller guarantees that the pages are from `into_raw`,
            // with the same count and guard pages, that this is their only
            // owner, and that nothing else uses the memory.
            region: unsafe { Region::from_raw(&RANGE, address, count, guards) },
        }
    }
}
