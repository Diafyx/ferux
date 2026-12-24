//! The frame allocator, which hands out physical memory.
//!
//! Physical memory is managed in *frames* of 4 KiB, the page size of the CPU.
//! [`init`] finds the free frames in the memory map that Limine provides.
//! [`allocate`] then hands out one frame, and [`allocate_contiguous`] several
//! in a row.
//!
//! Allocated memory is a [`Frames`] value. It is the only way to reach that
//! memory, and dropping it gives the frames back. So safe code cannot use
//! frames after it gave them back, and cannot give them back twice.
//!
//! The allocator keeps one bit for each frame in a bitmap, which is in
//! usable memory itself. Ferux reaches frames through Limine's higher-half
//! direct map.

mod bitmap;

use core::ops::Range;
use core::{ptr, slice};

use crate::boot::{self, MemoryKind, MemoryRegion};
use crate::sync::SpinLock;
use bitmap::Bitmap;

/// The size of a frame in bytes.
pub const FRAME_SIZE: usize = 4096;

/// Frames below this physical address, 1 MiB, are never handed out. Other
/// CPU cores start in 16-bit mode, at an address below 1 MiB.
const LOWEST_ADDRESS: u64 = 1024 * 1024;

/// Why the frame allocator could not be set up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitError {
    /// [`init`] succeeded before.
    AlreadyInitialized,
    /// There is no memory map. [`boot::memory_map`] says why.
    NoMemoryMap,
    /// Limine did not report the offset of its higher-half direct map.
    NoDirectMap,
    /// A usable region overlaps another region, so it may not be free.
    OverlappingRegions,
    /// The memory map has no usable frame at or above 1 MiB.
    NoUsableMemory,
    /// No usable region is large enough for the bitmap.
    NoRoomForBitmap,
}

/// There are not enough free frames for a request, or not enough in a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutOfFrames;

/// How many frames the allocator manages. Frames that it never hands out,
/// such as those below 1 MiB, are not counted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Frames that can be allocated.
    pub free: usize,
    /// Frames that are allocated, or hold the bitmap.
    pub used: usize,
}

static ALLOCATOR: FrameAllocator = FrameAllocator::new();

/// Sets up the frame allocator from the memory map. It can succeed only once.
pub fn init() -> Result<(), InitError> {
    let regions = boot::memory_map().map_err(|_| InitError::NoMemoryMap)?;
    let hhdm = boot::hhdm_offset().ok_or(InitError::NoDirectMap)?;
    let direct_map = ptr::with_exposed_provenance_mut(hhdm as usize);
    // SAFETY: Limine maps all usable memory in its direct map, readable and
    // writable, from a page-aligned offset on, and Ferux never removes that
    // mapping. Usable memory holds no data that is still needed, and Ferux
    // uses it only through this allocator. It is RAM that existed before the
    // kernel started, so every byte has a value.
    unsafe { ALLOCATOR.init(regions, direct_map) }
}

/// Allocates one frame, filled with zeros.
///
/// Before [`init`], there are no free frames.
pub fn allocate() -> Result<Frames<'static>, OutOfFrames> {
    ALLOCATOR.allocate(1, 1)
}

/// Allocates `count` frames in a row, filled with zeros. The physical address
/// of the first one is a multiple of `align` frames: for example, 512 gives
/// an address that is a multiple of 2 MiB.
///
/// # Panics
///
/// If `count` or `align` is 0.
pub fn allocate_contiguous(count: usize, align: usize) -> Result<Frames<'static>, OutOfFrames> {
    ALLOCATOR.allocate(count, align)
}

/// Returns how many frames are free and used. Both are 0 before [`init`].
pub fn counts() -> Counts {
    ALLOCATOR.counts()
}

/// A frame allocator. Ferux has one, in a static. Unit tests make their own.
struct FrameAllocator {
    /// `None` until `init` succeeds.
    state: SpinLock<Option<State>>,
}

struct State {
    /// Frame `n` starts at physical address `n * FRAME_SIZE`. The bitmap's
    /// own memory lives as long as the allocator, which is the only user of
    /// this reference.
    bitmap: Bitmap<'static>,
    /// Where physical address 0 is in the direct map.
    direct_map: *mut u8,
    /// The number of frames that the allocator manages.
    total: usize,
}

// SAFETY: The state only uses the pointer to compute the addresses of frames.
// The memory there does not belong to a thread.
unsafe impl Send for State {}

impl FrameAllocator {
    const fn new() -> Self {
        Self {
            state: SpinLock::new(None),
        }
    }

    /// Sets up the allocator for the usable memory in `regions`. On an error,
    /// no memory was touched.
    ///
    /// # Safety
    ///
    /// `direct_map` must be aligned to a frame, and adding a physical address
    /// to it must give a valid pointer to that address, for all usable memory
    /// in `regions` at or above 1 MiB. That memory must be initialized, stay
    /// readable and writable for as long as the allocator and its frames are
    /// used, and be used by nothing else.
    unsafe fn init(
        &self,
        regions: impl Iterator<Item = MemoryRegion> + Clone,
        direct_map: *mut u8,
    ) -> Result<(), InitError> {
        let mut state = self.state.lock();
        if state.is_some() {
            return Err(InitError::AlreadyInitialized);
        }
        let layout = Layout::new(regions.clone())?;

        let words = direct_map.wrapping_add(layout.bitmap.start * FRAME_SIZE);
        // SAFETY: `Layout::new` put the bitmap in whole frames of one usable
        // region, at or above 1 MiB, with room for all the words. The caller
        // guarantees that this memory is valid and that nothing else uses it.
        // The allocator does not hand it out, because its frames are marked as
        // used below. A frame is aligned for `u64`, and every bit pattern is
        // a valid `u64`.
        let words = unsafe {
            slice::from_raw_parts_mut(words.cast::<u64>(), Bitmap::words_for(layout.frames))
        };
        let mut bitmap = Bitmap::new(words);
        for frames in regions.filter_map(usable_frames) {
            if frames.start == layout.bitmap.start {
                bitmap.release(layout.bitmap.end..frames.end);
            } else {
                bitmap.release(frames);
            }
        }
        *state = Some(State {
            total: bitmap.free() + layout.bitmap.len(),
            bitmap,
            direct_map,
        });
        Ok(())
    }

    fn allocate(&self, count: usize, align: usize) -> Result<Frames<'_>, OutOfFrames> {
        assert!(count > 0, "a request needs at least one frame");
        assert!(align > 0, "the alignment must be at least one frame");
        let (first, start) = {
            let mut state = self.state.lock();
            let state = state.as_mut().ok_or(OutOfFrames)?;
            let first = state.bitmap.allocate(count, align).ok_or(OutOfFrames)?;
            (first, state.direct_map.wrapping_add(first * FRAME_SIZE))
        };
        // The lock is free again here, so interrupts are not off for the time
        // that the writes take.
        //
        // SAFETY: The bitmap only has usable frames, so `init`'s caller
        // guarantees that these are valid to write. They were free and are
        // marked as used now, so nothing else uses them.
        unsafe { ptr::write_bytes(start, 0, count * FRAME_SIZE) };
        Ok(Frames {
            allocator: self,
            first,
            count,
            start,
        })
    }

    fn counts(&self) -> Counts {
        self.state
            .lock()
            .as_ref()
            .map_or(Counts::default(), |state| Counts {
                free: state.bitmap.free(),
                used: state.total - state.bitmap.free(),
            })
    }
}

/// One frame, or several in a row, with one owner.
///
/// Dropping the value gives the frames back to the allocator. Passing it to
/// [`core::mem::forget`] keeps them in use for the rest of the run.
///
/// The contents can be used only while the value exists:
///
/// ```no_run
/// let frame = ferux_core::frames::allocate().unwrap();
/// let bytes = frame.bytes();
/// assert_eq!(bytes[0], 0);
/// drop(frame);
/// ```
///
/// Using them after the frames were given back does not compile:
///
/// ```compile_fail
/// let frame = ferux_core::frames::allocate().unwrap();
/// let bytes = frame.bytes();
/// drop(frame);
/// assert_eq!(bytes[0], 0);
/// ```
///
/// A second owner of the same frames does not compile either:
///
/// ```compile_fail
/// let frame = ferux_core::frames::allocate().unwrap();
/// let second = frame.clone();
/// ```
#[must_use = "dropping the frames gives them back at once"]
pub struct Frames<'a> {
    allocator: &'a FrameAllocator,
    /// The number of the first frame.
    first: usize,
    count: usize,
    /// The first byte of the frames in the direct map. This is a raw pointer
    /// and not a reference, because `drop` gives the memory to a new owner
    /// while this value still exists.
    start: *mut u8,
}

// SAFETY: The value owns its memory, like a `Box<[u8]>`, and the memory does
// not belong to a thread. The allocator is shared through a lock.
unsafe impl Send for Frames<'_> {}

impl Frames<'_> {
    /// The physical address of the first frame.
    pub fn physical_address(&self) -> u64 {
        (self.first * FRAME_SIZE) as u64
    }

    /// The number of frames.
    pub fn count(&self) -> usize {
        self.count
    }

    /// The contents of the frames.
    pub fn bytes(&self) -> &[u8] {
        // SAFETY: The frames are valid to read and initialized for as long as
        // this value exists, and only this value can reach them. While the
        // returned slice is in use, `self` is borrowed, so nothing writes to
        // them.
        unsafe { slice::from_raw_parts(self.start, self.count * FRAME_SIZE) }
    }

    /// The contents of the frames, to change them.
    pub fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: As for `bytes`, and the frames are valid to write. While
        // the returned slice is in use, `self` is borrowed mutably, so
        // nothing else reads or writes them.
        unsafe { slice::from_raw_parts_mut(self.start, self.count * FRAME_SIZE) }
    }
}

impl Drop for Frames<'_> {
    fn drop(&mut self) {
        let mut state = self.allocator.state.lock();
        let state = state
            .as_mut()
            .expect("frames exist only once the allocator is set up");
        state.bitmap.release(self.first..self.first + self.count);
    }
}

/// Returns the numbers of the whole frames in `region` that the allocator can
/// use, or `None` if there are none.
fn usable_frames(region: MemoryRegion) -> Option<Range<usize>> {
    if region.kind != MemoryKind::Usable {
        return None;
    }
    let size = FRAME_SIZE as u64;
    let start = region.base.max(LOWEST_ADDRESS).div_ceil(size) as usize;
    let end = (region.base.saturating_add(region.length) / size) as usize;
    (start < end).then_some(start..end)
}

/// Whether two regions share at least one byte.
fn overlap(a: &MemoryRegion, b: &MemoryRegion) -> bool {
    let end = |region: &MemoryRegion| region.base.saturating_add(region.length);
    a.base.max(b.base) < end(a).min(end(b))
}

/// Where the bitmap goes.
#[derive(Debug, PartialEq, Eq)]
struct Layout {
    /// The number of frames that the bitmap covers, from physical address 0
    /// to the end of the last usable frame.
    frames: usize,
    /// The frames that hold the bitmap. They are at the start of the usable
    /// frames of a region.
    bitmap: Range<usize>,
}

impl Layout {
    /// Checks the memory map and finds a place for the bitmap.
    fn new(regions: impl Iterator<Item = MemoryRegion> + Clone) -> Result<Self, InitError> {
        // Limine guarantees that usable regions overlap nothing. A mistake
        // there would hand out memory that is in use, so check it.
        for (index, region) in regions.clone().enumerate() {
            let mut others = regions.clone().enumerate().filter(|&(i, _)| i != index);
            if region.kind == MemoryKind::Usable
                && others.any(|(_, other)| overlap(&region, &other))
            {
                return Err(InitError::OverlappingRegions);
            }
        }
        let mut usable = regions.filter_map(usable_frames);
        let frames = usable
            .clone()
            .map(|frames| frames.end)
            .max()
            .ok_or(InitError::NoUsableMemory)?;
        let size = (Bitmap::words_for(frames) * size_of::<u64>()).div_ceil(FRAME_SIZE);
        let region = usable
            .find(|frames| frames.len() >= size)
            .ok_or(InitError::NoRoomForBitmap)?;
        Ok(Self {
            frames,
            bitmap: region.start..region.start + size,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;
    const SIZE: u64 = FRAME_SIZE as u64;

    fn region(base: u64, length: u64, kind: MemoryKind) -> MemoryRegion {
        MemoryRegion { base, length, kind }
    }

    fn usable(base: u64, length: u64) -> MemoryRegion {
        region(base, length, MemoryKind::Usable)
    }

    fn layout(regions: &[MemoryRegion]) -> Result<Layout, InitError> {
        Layout::new(regions.iter().copied())
    }

    #[test]
    fn only_whole_usable_frames_above_1_mib_count() {
        let frames = |base, length| usable_frames(usable(base, length));
        assert_eq!(frames(MIB, 2 * SIZE), Some(256..258));
        assert_eq!(frames(MIB + 1, 2 * SIZE), Some(257..258));
        assert_eq!(frames(MIB + 1, 2 * SIZE - 2), None, "no whole frame");
        assert_eq!(frames(MIB, SIZE - 1), None);
        assert_eq!(frames(MIB, 0), None);
        assert_eq!(frames(0, MIB), None, "all below 1 MiB");
        assert_eq!(frames(0, MIB + SIZE), Some(256..257), "crosses 1 MiB");
        assert_eq!(
            usable_frames(region(MIB, SIZE, MemoryKind::BootloaderReclaimable)),
            None
        );
    }

    #[test]
    fn the_bitmap_goes_in_the_first_region_with_room() {
        // 4 GiB plus 16 MiB is 1,052,672 frames. One bit each is 131,584
        // bytes, which need 33 frames.
        let map = [
            usable(0, 0xa_0000),
            usable(MIB, 32 * SIZE),
            region(2 * MIB, MIB, MemoryKind::Reserved),
            usable(3 * MIB, 33 * SIZE),
            usable(4096 * MIB, 16 * MIB),
        ];
        assert_eq!(
            layout(&map),
            Ok(Layout {
                frames: 1_052_672,
                bitmap: 768..801,
            })
        );
        assert_eq!(
            layout(&[usable(MIB, SIZE), usable(4096 * MIB, 32 * SIZE)]),
            Err(InitError::NoRoomForBitmap)
        );
    }

    #[test]
    fn maps_without_usable_frames_are_refused() {
        assert_eq!(layout(&[]), Err(InitError::NoUsableMemory));
        let map = [
            usable(0, 0xa_0000),
            region(MIB, 64 * MIB, MemoryKind::Reserved),
            usable(128 * MIB + 1, SIZE),
        ];
        assert_eq!(layout(&map), Err(InitError::NoUsableMemory));
    }

    #[test]
    fn overlaps_with_usable_memory_are_refused() {
        let reserved = |base, length| region(base, length, MemoryKind::Reserved);
        let free = usable(MIB, MIB);
        // Limine sorts the map by address, so the other region can come first.
        let check = |other| {
            let result = layout(&[free, other]).map(|_| ());
            assert_eq!(layout(&[other, free]).map(|_| ()), result);
            result
        };
        let refused = Err(InitError::OverlappingRegions);
        assert_eq!(check(reserved(2 * MIB - 1, 1)), refused);
        assert_eq!(check(reserved(0, MIB + 1)), refused);
        assert_eq!(check(reserved(0, u64::MAX)), refused);
        assert_eq!(check(usable(MIB, MIB)), refused);
        assert_eq!(check(reserved(2 * MIB, MIB)), Ok(()), "right after");
        assert_eq!(check(reserved(0, MIB)), Ok(()), "right before");
        assert_eq!(check(reserved(MIB + SIZE, 0)), Ok(()), "empty");
        let last_frame = u64::MAX - SIZE + 1;
        assert_eq!(check(reserved(last_frame, SIZE)), Ok(()), "ends at 2^64");
        // Regions that are not usable may overlap each other.
        let map = [free, reserved(4 * MIB, MIB), reserved(4 * MIB, 2 * MIB)];
        assert!(layout(&map).is_ok());
    }

    #[derive(Clone)]
    #[repr(align(4096))]
    struct Page {
        _bytes: [u8; FRAME_SIZE],
    }

    /// Whether every byte of some frames is `value`. Comparing whole frames is
    /// much faster under Miri than a loop over the bytes.
    fn filled(frames: &[u8], value: u8) -> bool {
        frames
            .chunks(FRAME_SIZE)
            .all(|frame| frame == [value; FRAME_SIZE])
    }

    /// The contents of every byte that no test has changed.
    const OLD: u8 = 0xaa;

    /// An allocator for memory that looks like `PAGES` frames at 1 MiB.
    struct TestMemory {
        allocator: FrameAllocator,
        start: *mut u8,
        // The allocator uses these pages through `start`.
        _pages: Vec<Page>,
    }

    const PAGES: usize = 16;

    impl TestMemory {
        /// Every usable region in `regions` must be in the `PAGES` frames at
        /// 1 MiB, or below 1 MiB.
        fn new(regions: &[MemoryRegion]) -> Result<Self, InitError> {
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
            // SAFETY: All usable memory at or above 1 MiB is in `pages`,
            // which is initialized, lives as long as the allocator, and is
            // used only through it.
            unsafe { allocator.init(regions.iter().copied(), direct_map)? };
            Ok(Self {
                allocator,
                start,
                _pages: pages,
            })
        }
    }

    #[test]
    fn frames_belong_to_one_owner_until_dropped() {
        let memory = TestMemory::new(&[usable(MIB, 4 * SIZE)]).unwrap();
        let allocator = &memory.allocator;
        assert_eq!(allocator.counts(), Counts { free: 3, used: 1 });

        let mut frames: Vec<_> = std::iter::from_fn(|| allocator.allocate(1, 1).ok()).collect();
        let addresses: Vec<_> = frames.iter().map(Frames::physical_address).collect();
        assert_eq!(addresses, [MIB + SIZE, MIB + 2 * SIZE, MIB + 3 * SIZE]);
        assert_eq!(allocator.counts(), Counts { free: 0, used: 4 });
        for (value, frame) in (1..).zip(&mut frames) {
            frame.bytes_mut().fill(value);
        }
        for (value, frame) in (1..).zip(&frames) {
            assert!(filled(frame.bytes(), value));
        }

        drop(frames.remove(1));
        assert_eq!(allocator.counts(), Counts { free: 1, used: 3 });
        let again = allocator.allocate(1, 1).unwrap();
        assert_eq!(again.physical_address(), MIB + 2 * SIZE);
        drop(again);
        drop(frames);
        assert_eq!(allocator.counts(), Counts { free: 3, used: 1 });
    }

    #[test]
    fn frames_are_zeroed_every_time() {
        let memory = TestMemory::new(&[usable(MIB, 3 * SIZE)]).unwrap();
        for _ in 0..2 {
            let mut frames = memory.allocator.allocate(2, 1).unwrap();
            assert_eq!(frames.bytes().len(), 2 * FRAME_SIZE);
            assert!(filled(frames.bytes(), 0));
            frames.bytes_mut().fill(0xff);
        }
    }

    #[test]
    fn runs_are_aligned_and_stay_inside_a_region() {
        // Frames 256 to 260 and 262 to 271. The bitmap is in frame 256.
        let map = [
            usable(MIB, 5 * SIZE),
            region(MIB + 5 * SIZE, SIZE, MemoryKind::Reserved),
            usable(MIB + 6 * SIZE, 10 * SIZE),
        ];
        let memory = TestMemory::new(&map).unwrap();
        let allocate = |count, align| memory.allocator.allocate(count, align);
        let run = allocate(5, 1).unwrap();
        assert_eq!(run.physical_address(), MIB + 6 * SIZE);
        assert_eq!(run.count(), 5);
        let aligned = allocate(1, 4).unwrap();
        assert_eq!(aligned.physical_address(), MIB + 4 * SIZE);
        assert!(allocate(6, 1).is_err(), "only 5 are left in a row");
        assert!(allocate(usize::MAX, 1).is_err());
        assert!(allocate(5, 1).is_ok());
    }

    #[test]
    fn memory_that_is_not_free_is_not_touched() {
        let map = [
            usable(0, 0xa_0000),
            region(MIB, SIZE, MemoryKind::Reserved),
            // Starts and ends in the middle of a frame.
            usable(MIB + SIZE + 8, 4 * SIZE),
        ];
        let memory = TestMemory::new(&map).unwrap();
        assert_eq!(memory.allocator.counts(), Counts { free: 2, used: 1 });
        let mut frames = memory.allocator.allocate(2, 1).unwrap();
        frames.bytes_mut().fill(1);
        assert!(memory.allocator.allocate(1, 1).is_err());
        for page in (0..PAGES).filter(|page| !(2..5).contains(page)) {
            // SAFETY: The pointer is to a page that `memory` owns and that no
            // frame covers, so nothing writes to it.
            let bytes =
                unsafe { slice::from_raw_parts(memory.start.add(page * FRAME_SIZE), FRAME_SIZE) };
            assert!(filled(bytes, OLD), "page {page}");
        }
    }

    #[test]
    fn one_usable_frame_only_holds_the_bitmap() {
        let memory = TestMemory::new(&[usable(MIB, SIZE)]).unwrap();
        assert_eq!(memory.allocator.counts(), Counts { free: 0, used: 1 });
        assert!(memory.allocator.allocate(1, 1).is_err());
    }

    #[test]
    fn nothing_can_be_allocated_before_init() {
        let allocator = FrameAllocator::new();
        assert!(allocator.allocate(1, 1).is_err());
        assert_eq!(allocator.counts(), Counts::default());
        // On the host, there is no bootloader.
        assert_eq!(init(), Err(InitError::NoMemoryMap));
        assert!(allocate().is_err());
    }

    #[test]
    fn init_succeeds_only_once() {
        let memory = TestMemory::new(&[usable(MIB, 2 * SIZE)]).unwrap();
        let frame = memory.allocator.allocate(1, 1).unwrap();
        let direct_map = memory.start.wrapping_sub(MIB as usize);
        // SAFETY: There is no usable memory in this map, and the call is
        // refused before it uses the pointer.
        let again = unsafe { memory.allocator.init(std::iter::empty(), direct_map) };
        assert_eq!(again, Err(InitError::AlreadyInitialized));
        drop(frame);
        assert_eq!(memory.allocator.counts(), Counts { free: 1, used: 1 });
    }

    #[test]
    #[should_panic(expected = "at least one frame")]
    fn a_request_for_no_frames_panics() {
        let _ = FrameAllocator::new().allocate(0, 1);
    }

    #[test]
    #[should_panic(expected = "the alignment must be at least one frame")]
    fn an_alignment_of_no_frames_panics() {
        let _ = FrameAllocator::new().allocate(1, 0);
    }

    #[test]
    fn threads_never_get_the_same_frame() {
        const ROUNDS: usize = if cfg!(miri) { 50 } else { 5_000 };
        let memory = TestMemory::new(&[usable(MIB, PAGES as u64 * SIZE)]).unwrap();
        let allocator = &memory.allocator;
        let before = allocator.counts();
        std::thread::scope(|scope| {
            for value in 1..=4 {
                scope.spawn(move || {
                    for round in 0..ROUNDS {
                        let Ok(mut frames) = allocator.allocate(1 + round % 3, 1) else {
                            continue;
                        };
                        assert!(filled(frames.bytes(), 0));
                        frames.bytes_mut().fill(value);
                        assert!(filled(frames.bytes(), value));
                    }
                });
            }
        });
        assert_eq!(allocator.counts(), before);
    }

    #[test]
    fn frames_can_move_to_another_thread() {
        let memory = TestMemory::new(&[usable(MIB, 2 * SIZE)]).unwrap();
        let mut frame = memory.allocator.allocate(1, 1).unwrap();
        frame.bytes_mut()[0] = 7;
        std::thread::scope(|scope| {
            scope.spawn(move || assert_eq!(frame.bytes()[0], 7));
        });
        assert_eq!(memory.allocator.counts(), Counts { free: 1, used: 1 });
    }
}
