//! Ordinary memory in place of physical memory, for the unit tests.

use core::slice;

use super::{FRAME_SIZE, FrameAllocator, InitError, ReclaimError};
use crate::boot::{BootloaderMemory, MemoryKind, MemoryRegion};

pub(crate) const MIB: u64 = 1024 * 1024;
pub(crate) const SIZE: u64 = FRAME_SIZE as u64;

pub(crate) fn region(base: u64, length: u64, kind: MemoryKind) -> MemoryRegion {
    MemoryRegion { base, length, kind }
}

pub(crate) fn usable(base: u64, length: u64) -> MemoryRegion {
    region(base, length, MemoryKind::Usable)
}

pub(crate) fn reclaimable(base: u64, length: u64) -> MemoryRegion {
    region(base, length, MemoryKind::BootloaderReclaimable)
}

/// Whether every byte of some frames is `value`. Comparing whole frames is
/// much faster under Miri than a loop over the bytes.
pub(crate) fn filled(frames: &[u8], value: u8) -> bool {
    frames
        .chunks(FRAME_SIZE)
        .all(|frame| frame == [value; FRAME_SIZE])
}

#[derive(Clone)]
#[repr(align(4096))]
struct Page {
    _bytes: [u8; FRAME_SIZE],
}

/// The contents of every byte that no test has changed.
pub(crate) const OLD: u8 = 0xaa;

/// An allocator for memory that looks like frames at 1 MiB.
pub(crate) struct TestMemory {
    pub(crate) allocator: FrameAllocator,
    pub(crate) start: *mut u8,
    /// The allocator uses the contents of these pages through `start`.
    pages: Vec<Page>,
}

pub(crate) const PAGES: usize = 16;

impl TestMemory {
    /// Every usable or reclaimable region in `regions` must be in the `PAGES`
    /// frames at 1 MiB, or below 1 MiB.
    pub(crate) fn new(regions: &[MemoryRegion]) -> Result<Self, InitError> {
        Self::with_pages(regions, PAGES)
    }

    /// Memory with `count` free frames in a row, for tests that need more than
    /// `PAGES`. One more frame holds the bitmap.
    pub(crate) fn with_free_frames(count: usize) -> Self {
        let pages = count + 1;
        Self::with_pages(&[usable(MIB, pages as u64 * SIZE)], pages)
            .expect("the memory map is right")
    }

    /// The same as `new`, with `count` frames in place of `PAGES`.
    fn with_pages(regions: &[MemoryRegion], count: usize) -> Result<Self, InitError> {
        let end = MIB + count as u64 * SIZE;
        let kinds = [MemoryKind::Usable, MemoryKind::BootloaderReclaimable];
        for region in regions.iter().filter(|r| kinds.contains(&r.kind)) {
            assert!(region.base + region.length <= end);
        }
        let mut pages = vec![
            Page {
                _bytes: [OLD; FRAME_SIZE]
            };
            count
        ];
        let start = pages.as_mut_ptr().cast::<u8>();
        let allocator = FrameAllocator::new();
        let direct_map = start.wrapping_sub(MIB as usize);
        // SAFETY: All usable memory at or above 1 MiB is in `pages`, which is
        // initialized, lives as long as the allocator, and is used only
        // through it.
        unsafe { allocator.init(regions.iter().copied(), direct_map)? };
        Ok(Self {
            allocator,
            start,
            pages,
        })
    }

    /// `regions` must be the ones that `new` got. Call it only once.
    pub(crate) fn reclaim(&self, regions: &[MemoryRegion]) -> Result<usize, ReclaimError> {
        // SAFETY: The memory is in `pages`, as `new` checked, where no
        // bootloader left anything. Each test makes only one value for it.
        let memory = unsafe { BootloaderMemory::new() };
        // SAFETY: As in `with_pages`, for the reclaimable regions, which the
        // allocator has not used before.
        unsafe { self.allocator.reclaim(regions.iter().copied(), memory) }
    }

    /// The contents of page `page`, which must not be in a frame.
    pub(crate) fn page(&self, page: usize) -> &[u8] {
        assert!(page < self.pages.len());
        // SAFETY: The pointer is to a page that `self` owns and that no frame
        // covers, so nothing writes to it.
        unsafe { slice::from_raw_parts(self.start.add(page * FRAME_SIZE), FRAME_SIZE) }
    }

    /// Where physical address 0 would be. Adding the address of a frame gives a
    /// valid pointer to the frame.
    pub(crate) fn direct_map(&self) -> *mut u8 {
        self.start.wrapping_sub(MIB as usize)
    }
}
