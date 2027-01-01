//! The frame allocator, which hands out physical memory.
//!
//! Physical memory is managed in *frames* of 4 KiB, the page size of the CPU.
//! [`init`] finds the free frames in the memory map that Limine provides.
//! [`allocate`] then hands out one frame, and [`allocate_contiguous`] several
//! in a row. Once the kernel no longer needs the memory that Limine used,
//! `reclaim_bootloader_memory` adds it to the free frames.
//!
//! Allocated memory is a [`Frames`] value. It is the only way to reach that
//! memory, and dropping it gives the frames back. So safe code cannot use
//! frames after it gave them back, and cannot give them back twice.
//!
//! Only `paging` and `heap` go another way: a page table entry can own a frame in
//! place of the `Frames` value, and the heap keeps its frames for good.
//!
//! The allocator keeps one bit for each frame in a bitmap, which is in
//! usable memory itself. Ferux reaches frames through the higher-half direct
//! map, which has the same offset in Limine's page tables and in Ferux's own.

#[cfg(test)]
pub(crate) mod fixtures;

use core::ops::Range;
use core::{ptr, slice};

use crate::bitmap::{self, Bitmap};
#[cfg(any(target_os = "none", test))]
use crate::boot::BootloaderMemory;
use crate::boot::{self, MemoryKind, MemoryRegion};
#[cfg(target_os = "none")]
use crate::cpu::gdt;
#[cfg(target_os = "none")]
use crate::paging;
use crate::sync::SpinLock;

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

/// Why the memory that the bootloader used was not added to the free frames.
/// The number of free frames did not change.
#[cfg(any(target_os = "none", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReclaimError {
    /// The CPU does not use Ferux's own GDT yet, and the bootloader's GDT is in
    /// this memory.
    BootloaderGdt,
    /// The CPU does not use Ferux's own page tables yet, and the bootloader's
    /// page tables are in this memory.
    BootloaderPageTables,
    /// There is no memory map. [`boot::memory_map`] says why.
    NoMemoryMap,
    /// The memory was added before, or an earlier call found overlapping
    /// regions.
    AlreadyReclaimed,
    /// [`init`] has not succeeded yet.
    NotInitialized,
    /// A region that the bootloader used overlaps another region, so it may
    /// not be free. None of these regions is used.
    OverlappingRegions,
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

/// The frame allocator of the kernel.
pub(crate) static ALLOCATOR: FrameAllocator = FrameAllocator::new();

/// Sets up the frame allocator from the memory map. It can succeed only once.
pub fn init() -> Result<(), InitError> {
    let regions = boot::memory_map().map_err(|_| InitError::NoMemoryMap)?;
    let hhdm = boot::hhdm_offset().ok_or(InitError::NoDirectMap)?;
    let direct_map = ptr::with_exposed_provenance_mut(hhdm as usize);
    // SAFETY: Limine maps all usable memory in its direct map, readable and
    // writable, from a page-aligned offset on. Ferux's own page tables map it
    // at the same offset with the same rights, which `paging::init` checks
    // before it switches to them, and Ferux never removes that mapping.
    // Usable memory holds no data that is still needed, and Ferux uses it
    // only through this allocator. It is RAM that existed before the kernel
    // started, so every byte has a value. The memory map is a copy that never
    // changes, so every clone of `regions` gives the same regions.
    unsafe { ALLOCATOR.init(regions, direct_map) }
}

/// Adds the memory that the bootloader used to the free frames, and returns
/// how many frames that is. Frames below 1 MiB are left out.
///
/// Call it once, at boot, after [`gdt::init`] and [`paging::init`]. Until
/// then, the CPU uses tables in this memory, and the call is refused.
///
/// The [`boot`] functions work as before, because they return copies.
#[cfg(target_os = "none")]
pub fn reclaim_bootloader_memory() -> Result<usize, ReclaimError> {
    // Ask the CPU, because it must have finished the change to the new GDT.
    if !boot::kernel_image().contains(&gdt::active().gdt) {
        return Err(ReclaimError::BootloaderGdt);
    }
    if !paging::own_tables_active() {
        return Err(ReclaimError::BootloaderPageTables);
    }
    let regions = boot::memory_map().map_err(|_| ReclaimError::NoMemoryMap)?;
    let memory = boot::take_bootloader_memory().ok_or(ReclaimError::AlreadyReclaimed)?;
    // SAFETY: `init` got the same memory map, which never changes, so every
    // clone of `regions` gives the same regions. `paging::init` checked that
    // Ferux's own page tables map all bootloader-reclaimable memory in the
    // direct map, readable and writable, at the offset that `init` got. They
    // are active, and Ferux never removes that mapping. The memory is RAM
    // that existed before the kernel started, so every byte has a value.
    //
    // Limine and the firmware kept their data there. Nothing uses it any more.
    // Some of the reasons below need that Limine answers only the requests of
    // `boot`. The markers around them and the check of the kernel file in the
    // build tool make sure of that (see `boot::Requests`):
    // - Code: `memory` was the right to read the responses. Everything that
    //   Ferux still needs is a copy in the kernel image.
    // - The stack: the entry point switched to the kernel stack for good.
    //   `paging::init` checked that the code runs on it.
    // - The CPU: the GDT is in the kernel image, as checked above, and so are
    //   the TSS and the IDT, because `gdt::init` and `idt::init` set up
    //   statics. `gdt::init` turned off the LDT. The page tables are in frames
    //   of this allocator, and the switch to them dropped everything that the
    //   CPU had cached from Limine's tables.
    // - Other CPU cores: Limine starts them only if a request asks for it, and
    //   none in `boot` does.
    // - Devices: Limine turns off the IOMMUs, whose tables the firmware may
    //   have put there. It would leave them on only if a request in `boot`
    //   asked for that.
    // - The firmware: Limine ended its boot services, and the UEFI
    //   specification gives this memory to the operating system then. Ferux
    //   cannot check that devices and CPU cores which the firmware used keep
    //   to that.
    // The kernel image, the framebuffer and the modules are not in this memory
    // either: `paging::init` refuses to map the same page twice.
    unsafe { ALLOCATOR.reclaim(regions, memory) }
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
pub(crate) struct FrameAllocator {
    /// `None` until `init` succeeds.
    state: SpinLock<Option<State>>,
}

struct State {
    /// Frame `n` starts at physical address `n * FRAME_SIZE`. The bitmap's
    /// own memory lives as long as the allocator, which is the only user of
    /// this reference.
    bitmap: Bitmap<&'static mut [u64]>,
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
    /// used, and be used by nothing else. Every clone of `regions` must give
    /// the same regions.
    ///
    /// Bootloader-reclaimable memory need not be free yet. It is not touched
    /// before `reclaim`.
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
            slice::from_raw_parts_mut(words.cast::<u64>(), bitmap::words_for(layout.frames))
        };
        let mut bitmap = Bitmap::new(words);
        for frames in whole_frames(regions, MemoryKind::Usable) {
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

    /// Marks the bootloader-reclaimable memory in `regions` as free, and
    /// returns the number of frames. On an error, no frame was marked.
    ///
    /// # Panics
    ///
    /// If the memory goes beyond the bitmap, because `init` got other regions.
    ///
    /// # Safety
    ///
    /// - `_memory` must be the value for the memory in `regions`. The call takes
    ///   it, so that no code can read what the bootloader left there any more.
    /// - The conditions of `init` must hold for all bootloader-reclaimable
    ///   memory in `regions` at or above 1 MiB, with the `direct_map` that
    ///   `init` got. In particular, nothing else may use that memory any more.
    ///   Every clone of `regions` must give the same regions here too.
    #[cfg(any(target_os = "none", test))]
    unsafe fn reclaim(
        &self,
        regions: impl Iterator<Item = MemoryRegion> + Clone,
        _memory: BootloaderMemory,
    ) -> Result<usize, ReclaimError> {
        let mut state = self.state.lock();
        let state = state.as_mut().ok_or(ReclaimError::NotInitialized)?;
        let kind = MemoryKind::BootloaderReclaimable;
        if any_overlap(&regions, kind) {
            return Err(ReclaimError::OverlappingRegions);
        }
        let mut count = 0;
        for frames in whole_frames(regions, kind) {
            count += frames.len();
            state.bitmap.release(frames);
        }
        state.total += count;
        Ok(count)
    }

    /// See [`allocate_contiguous`].
    pub(crate) fn allocate(&self, count: usize, align: usize) -> Result<Frames<'_>, OutOfFrames> {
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
        // SAFETY: The bitmap only has frames that the callers of `init` and
        // `reclaim` gave to the allocator, and they guarantee that these are
        // valid to write. They were free and are marked as used now, so
        // nothing else uses them.
        unsafe { ptr::write_bytes(start, 0, count * FRAME_SIZE) };
        Ok(Frames {
            allocator: self,
            first,
            count,
            start,
        })
    }

    /// Marks `frames` as free.
    ///
    /// # Safety
    ///
    /// The caller must own the frames and give them up. Nothing may use their
    /// memory any more.
    unsafe fn release(&self, frames: Range<usize>) {
        let mut state = self.state.lock();
        let state = state
            .as_mut()
            .expect("frames exist only once the allocator is set up");
        state.bitmap.release(frames);
    }

    /// Gives back one frame whose owner was forgotten with
    /// [`core::mem::forget`], by its physical address.
    ///
    /// # Panics
    ///
    /// If the frame is free already.
    ///
    /// # Safety
    ///
    /// The address must be that of a frame from this allocator. Its [`Frames`]
    /// value must have been forgotten, and the frame not given back since then.
    /// Nothing may be able to reach its memory any more, also not through a
    /// translation that the CPU has cached.
    // Only `paging` uses it, in code that host builds do not have.
    #[cfg(any(target_os = "none", test))]
    pub(crate) unsafe fn free(&self, address: u64) {
        let frame = address as usize / FRAME_SIZE;
        // SAFETY: The caller guarantees that the frame has no owner any more,
        // was not given back yet, and that nothing can reach its memory.
        unsafe { self.release(frame..frame + 1) };
    }

    /// See [`counts`].
    pub(crate) fn counts(&self) -> Counts {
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

    /// The contents of the frames as page tables, one in each frame.
    // Only the kernel builds of `paging` use it.
    #[cfg(any(target_os = "none", test))]
    pub(crate) fn tables_mut(&mut self) -> &mut [[u64; FRAME_SIZE / 8]] {
        // SAFETY: As for `bytes_mut`. A frame is aligned for `u64` and exactly
        // as large as one table, and every bit pattern is a valid `u64`.
        unsafe { slice::from_raw_parts_mut(self.start.cast(), self.count) }
    }

    /// Keeps the frames in use for the rest of the run, and returns the start
    /// of their memory.
    ///
    /// The pointer is computed from the allocator's pointer to the direct map,
    /// so it may access the memory of all frames, not only of these.
    // Only the heap uses it, which host builds do not have.
    #[cfg(any(target_os = "none", test))]
    pub(crate) fn into_raw(self) -> *mut u8 {
        let start = self.start;
        core::mem::forget(self);
        start
    }

    /// Keeps the first `count` frames and gives the others back.
    ///
    /// # Panics
    ///
    /// If `count` is 0, or more than there are.
    #[cfg(any(target_os = "none", test))]
    pub(crate) fn truncate(&mut self, count: usize) {
        assert!(
            (1..=self.count).contains(&count),
            "cannot keep {count} of {} frames",
            self.count
        );
        let unused = self.first + count..self.first + self.count;
        self.count = count;
        // SAFETY: This value owned the frames, and does not cover them any
        // more, because `count` is smaller now. It is borrowed mutably here, so
        // no slice of its memory is in use.
        unsafe { self.allocator.release(unused) };
    }
}

impl Drop for Frames<'_> {
    fn drop(&mut self) {
        // SAFETY: This value owns the frames, and nothing can use it after
        // this. Every slice of its memory borrows it, so none is in use.
        unsafe { self.allocator.release(self.first..self.first + self.count) };
    }
}

/// Returns the numbers of the whole frames at or above 1 MiB in each region of
/// the kind `kind`. Regions without such a frame are left out.
fn whole_frames(
    regions: impl Iterator<Item = MemoryRegion> + Clone,
    kind: MemoryKind,
) -> impl Iterator<Item = Range<usize>> + Clone {
    regions
        .filter(move |region| region.kind == kind)
        .filter_map(|region| {
            let size = FRAME_SIZE as u64;
            let start = region.base.max(LOWEST_ADDRESS).div_ceil(size) as usize;
            let end = (region.base.saturating_add(region.length) / size) as usize;
            (start < end).then_some(start..end)
        })
}

/// Whether a region of the kind `kind` overlaps any other region.
///
/// Limine guarantees that usable and bootloader-reclaimable regions overlap
/// nothing. A mistake there would hand out memory that is in use, so it is
/// checked.
fn any_overlap(regions: &(impl Iterator<Item = MemoryRegion> + Clone), kind: MemoryKind) -> bool {
    regions.clone().enumerate().any(|(index, region)| {
        let mut others = regions.clone().enumerate().filter(|&(i, _)| i != index);
        region.kind == kind && others.any(|(_, other)| overlap(&region, &other))
    })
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
    /// to the end of the last frame that is usable or that the bootloader
    /// used.
    frames: usize,
    /// The frames that hold the bitmap. They are at the start of the usable
    /// frames of a region.
    bitmap: Range<usize>,
}

impl Layout {
    /// Checks the memory map and finds a place for the bitmap.
    fn new(regions: impl Iterator<Item = MemoryRegion> + Clone) -> Result<Self, InitError> {
        if any_overlap(&regions, MemoryKind::Usable) {
            return Err(InitError::OverlappingRegions);
        }
        let mut usable = whole_frames(regions.clone(), MemoryKind::Usable);
        let usable_end = usable
            .clone()
            .map(|frames| frames.end)
            .max()
            .ok_or(InitError::NoUsableMemory)?;
        // The bitmap cannot grow later, so it has room for the bootloader's
        // memory from the start.
        let frames = whole_frames(regions, MemoryKind::BootloaderReclaimable)
            .map(|frames| frames.end)
            .fold(usable_end, usize::max);
        let size = (bitmap::words_for(frames) * size_of::<u64>()).div_ceil(FRAME_SIZE);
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
    use super::fixtures::{MIB, OLD, PAGES, SIZE, TestMemory, filled, reclaimable, region, usable};
    use super::*;

    fn layout(regions: &[MemoryRegion]) -> Result<Layout, InitError> {
        Layout::new(regions.iter().copied())
    }

    #[test]
    fn only_whole_frames_above_1_mib_count() {
        let frames_of = |region| whole_frames(std::iter::once(region), MemoryKind::Usable).next();
        let frames = |base, length| frames_of(usable(base, length));
        assert_eq!(frames(MIB, 2 * SIZE), Some(256..258));
        assert_eq!(frames(MIB + 1, 2 * SIZE), Some(257..258));
        assert_eq!(frames(MIB + 1, 2 * SIZE - 2), None, "no whole frame");
        assert_eq!(frames(MIB, SIZE - 1), None);
        assert_eq!(frames(MIB, 0), None);
        assert_eq!(frames(0, MIB), None, "all below 1 MiB");
        assert_eq!(frames(0, MIB + SIZE), Some(256..257), "crosses 1 MiB");
        assert_eq!(frames_of(reclaimable(MIB, SIZE)), None, "another kind");
    }

    #[test]
    fn the_bitmap_covers_the_memory_of_the_bootloader() {
        // 128 MiB and one frame are 32,769 frames, which need 4,104 bytes. The
        // usable memory alone would need only 40 bytes.
        let map = [usable(MIB, 4 * SIZE), reclaimable(128 * MIB, SIZE)];
        assert_eq!(
            layout(&map),
            Ok(Layout {
                frames: 32_769,
                bitmap: 256..258,
            })
        );
        // Usable memory can also be the last, such as memory above 4 GiB.
        let map = [
            usable(MIB, 4 * SIZE),
            reclaimable(2 * MIB, SIZE),
            usable(128 * MIB, SIZE),
        ];
        assert_eq!(layout(&map).map(|layout| layout.frames), Ok(32_769));
        // The bitmap itself never goes there, because it is not free yet.
        let map = [usable(MIB, SIZE), reclaimable(128 * MIB, 4 * SIZE)];
        assert_eq!(layout(&map), Err(InitError::NoRoomForBitmap));
        let map = [reclaimable(MIB, 4 * SIZE)];
        assert_eq!(layout(&map), Err(InitError::NoUsableMemory));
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

    /// Under Miri, this also checks that the pointer to one frame may access
    /// another one. The heap relies on that.
    #[test]
    fn frames_that_became_a_pointer_stay_in_use() {
        let memory = TestMemory::new(&[usable(MIB, 3 * SIZE)]).unwrap();
        let first = memory.allocator.allocate(1, 1).unwrap().into_raw();
        let second = memory.allocator.allocate(1, 1).unwrap().into_raw();
        assert_eq!(first, memory.start.wrapping_add(FRAME_SIZE));
        assert_eq!(memory.allocator.counts(), Counts { free: 0, used: 3 });
        // SAFETY: The frames are never given back, so only these two pointers
        // are used for them, and `memory` still exists.
        unsafe { second.with_addr(first.addr()).write(1) };
        // SAFETY: As above.
        assert_eq!(unsafe { first.read() }, 1);
    }

    #[test]
    fn page_tables_cover_all_frames() {
        let memory = TestMemory::new(&[usable(MIB, 4 * SIZE)]).unwrap();
        let mut frames = memory.allocator.allocate(3, 1).unwrap();
        let tables = frames.tables_mut();
        assert_eq!(tables.len(), 3);
        assert!(tables.iter().all(|table| table == &[0; 512]));
        tables[0][0] = 0x0807_0605_0403_0201;
        tables[2][511] = u64::MAX;
        let bytes = frames.bytes();
        assert_eq!(bytes[..8], [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(bytes[3 * FRAME_SIZE - 8..], [0xff; 8]);
    }

    #[test]
    fn truncate_gives_the_other_frames_back() {
        let memory = TestMemory::new(&[usable(MIB, 6 * SIZE)]).unwrap();
        let allocator = &memory.allocator;
        let mut frames = allocator.allocate(5, 1).unwrap();
        frames.bytes_mut().fill(1);
        frames.truncate(5);
        assert_eq!(allocator.counts(), Counts { free: 0, used: 6 });
        frames.truncate(2);
        assert_eq!(allocator.counts(), Counts { free: 3, used: 3 });
        assert_eq!(frames.count(), 2);
        assert_eq!(frames.bytes().len(), 2 * FRAME_SIZE);

        // The other frames get a new owner, and the first two stay.
        let mut others = allocator.allocate(3, 1).unwrap();
        assert_eq!(others.physical_address(), MIB + 3 * SIZE);
        others.bytes_mut().fill(2);
        assert!(filled(frames.bytes(), 1));
        drop(frames);
        assert_eq!(allocator.counts(), Counts { free: 2, used: 4 });
    }

    #[test]
    #[should_panic(expected = "cannot keep 0 of 2 frames")]
    fn truncate_must_keep_a_frame() {
        let memory = TestMemory::new(&[usable(MIB, 4 * SIZE)]).unwrap();
        memory.allocator.allocate(2, 1).unwrap().truncate(0);
    }

    #[test]
    fn a_forgotten_frame_can_be_freed_by_its_address() {
        let memory = TestMemory::new(&[usable(MIB, 4 * SIZE)]).unwrap();
        let allocator = &memory.allocator;
        let frames = [(); 3].map(|()| allocator.allocate(1, 1).unwrap());
        let address = frames[1].physical_address();
        std::mem::forget(frames);
        assert_eq!(allocator.counts(), Counts { free: 0, used: 4 });
        // SAFETY: The frame is from this allocator, its owner was forgotten
        // above, and nothing uses its memory.
        unsafe { allocator.free(address) };
        assert_eq!(allocator.counts(), Counts { free: 1, used: 3 });
        let again = allocator.allocate(1, 1).unwrap();
        assert_eq!(again.physical_address(), address);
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
            assert!(filled(memory.page(page), OLD), "page {page}");
        }
    }

    #[test]
    fn the_memory_of_the_bootloader_is_free_after_the_reclaim() {
        let map = [
            // Like the first page in QEMU. It is below 1 MiB.
            reclaimable(0, SIZE),
            // Pages 0 to 2. The bitmap is in page 0.
            usable(MIB, 3 * SIZE),
            // Pages 3 and 4, right after usable memory.
            reclaimable(MIB + 3 * SIZE, 2 * SIZE),
            region(MIB + 5 * SIZE, SIZE, MemoryKind::AcpiReclaimable),
            // Starts and ends in the middle of a frame, so only page 7.
            reclaimable(MIB + 6 * SIZE + 8, 2 * SIZE),
        ];
        let memory = TestMemory::new(&map).unwrap();
        let allocator = &memory.allocator;
        assert_eq!(allocator.counts(), Counts { free: 2, used: 1 });
        let held = allocator.allocate(1, 1).unwrap();
        assert!(allocator.allocate(2, 1).is_err(), "not free yet");
        for page in 3..PAGES {
            assert!(filled(memory.page(page), OLD), "page {page}");
        }

        assert_eq!(memory.reclaim(&map), Ok(3));
        assert_eq!(allocator.counts(), Counts { free: 4, used: 2 });
        // Page 2 was usable, and pages 3 and 4 are from the bootloader.
        let mut run = allocator.allocate(3, 1).unwrap();
        assert_eq!(run.physical_address(), MIB + 2 * SIZE);
        assert!(filled(run.bytes(), 0));
        run.bytes_mut().fill(1);
        let last = allocator.allocate(1, 1).unwrap();
        assert_eq!(last.physical_address(), MIB + 7 * SIZE);
        assert!(allocator.allocate(1, 1).is_err());
        for page in [5, 6].into_iter().chain(8..PAGES) {
            assert!(filled(memory.page(page), OLD), "page {page}");
        }
        assert!(filled(run.bytes(), 1));

        drop((held, run, last));
        assert_eq!(allocator.counts(), Counts { free: 5, used: 1 });
    }

    #[test]
    fn an_overlap_with_the_memory_of_the_bootloader_is_refused() {
        let refused = [
            region(MIB + 5 * SIZE - 1, 1, MemoryKind::Reserved),
            reclaimable(MIB + 4 * SIZE, 4 * SIZE),
        ];
        for other in refused {
            let map = [
                usable(MIB, 2 * SIZE),
                // This one is fine, but it is not used either.
                reclaimable(MIB + 2 * SIZE, SIZE),
                reclaimable(MIB + 4 * SIZE, SIZE),
                other,
            ];
            let memory = TestMemory::new(&map).unwrap();
            let before = memory.allocator.counts();
            assert_eq!(memory.reclaim(&map), Err(ReclaimError::OverlappingRegions));
            assert_eq!(memory.allocator.counts(), before);
            assert!(memory.allocator.allocate(2, 1).is_err());
        }
    }

    #[test]
    fn nothing_can_be_reclaimed_before_init() {
        let allocator = FrameAllocator::new();
        // SAFETY: There is no memory in this map, and no other value.
        let result = unsafe { allocator.reclaim(std::iter::empty(), BootloaderMemory::new()) };
        assert_eq!(result, Err(ReclaimError::NotInitialized));
        assert_eq!(allocator.counts(), Counts::default());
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
