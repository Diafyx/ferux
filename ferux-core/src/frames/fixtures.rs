//! Ordinary memory in place of physical memory, for the unit tests.

use super::{FRAME_SIZE, FrameAllocator, InitError};
use crate::boot::{MemoryKind, MemoryRegion};

pub(super) const MIB: u64 = 1024 * 1024;
pub(super) const SIZE: u64 = FRAME_SIZE as u64;

pub(super) fn region(base: u64, length: u64, kind: MemoryKind) -> MemoryRegion {
    MemoryRegion { base, length, kind }
}

pub(super) fn usable(base: u64, length: u64) -> MemoryRegion {
    region(base, length, MemoryKind::Usable)
}

/// Whether every byte of some frames is `value`. Comparing whole frames is
/// much faster under Miri than a loop over the bytes.
pub(super) fn filled(frames: &[u8], value: u8) -> bool {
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
pub(super) const OLD: u8 = 0xaa;

/// An allocator for memory that looks like `PAGES` frames at 1 MiB.
pub(super) struct TestMemory {
    pub(super) allocator: FrameAllocator,
    pub(super) start: *mut u8,
    // The allocator uses these pages through `start`.
    _pages: Vec<Page>,
}

pub(super) const PAGES: usize = 16;

impl TestMemory {
    /// Every usable region in `regions` must be in the `PAGES` frames at
    /// 1 MiB, or below 1 MiB.
    pub(super) fn new(regions: &[MemoryRegion]) -> Result<Self, InitError> {
        let end = MIB + PAGES as u64 * SIZE;
        for region in regions.iter().filter(|r| r.kind == MemoryKind::Usable) {
            assert!(region.base + region.length <= end);
        }
        let mut pages = vec![
            Page {
                _bytes: [OLD; FRAME_SIZE]
            };
            PAGES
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
            _pages: pages,
        })
    }
}
