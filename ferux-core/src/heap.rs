//! The kernel heap, which gives memory to the types in Rust's `alloc` library,
//! such as `Box`, `Vec` and `String`.
//!
//! A small request gets a *block*. Block sizes are powers of two, from 8 bytes
//! to a whole frame, and a request gets the smallest block that it fits in.
//! Each block size is a *class* with its own list of free blocks. When a list
//! is empty, the heap takes one frame and splits it into blocks of that size.
//! The list is inside the free blocks: each one holds the address of the next.
//!
//! A frame starts at a multiple of its size, so a block does too. That gives
//! every alignment up to a frame. Larger alignments are refused as out of
//! memory.
//!
//! A request larger than a frame gets pages of its own, and freeing it gives
//! them back.
//!
//! When there is no memory, the heap returns an error, and everything that is
//! allocated stays as it was. Only page tables that were added for a large
//! request stay. The heap keeps the frames that it took for blocks, also when
//! all of their blocks are free.
//!
//! The heap calls the frame allocator and `paging::pages` only while its own
//! lock is free. They must never use the heap themselves, because it would
//! call itself without end.
//!
//! Interrupt handlers must not use the heap. An attempt panics.

use core::alloc::{GlobalAlloc, Layout};
use core::ptr::{self, NonNull};

#[cfg(target_os = "none")]
use crate::cpu;
#[cfg(target_os = "none")]
use crate::frames;
use crate::frames::FRAME_SIZE;
#[cfg(target_os = "none")]
use crate::paging::pages::{self, Guards, Pages};
use crate::sync::SpinLock;

/// The size of the smallest blocks. A free block must have room for a
/// [`Node`].
const SMALLEST: usize = 8;

/// The size of the largest blocks. A block comes from one frame, so it cannot
/// be larger.
const LARGEST: usize = FRAME_SIZE;

/// The number of block sizes.
const CLASSES: usize = (LARGEST.ilog2() - SMALLEST.ilog2()) as usize + 1;

const _: () = assert!(SMALLEST.is_power_of_two() && LARGEST.is_power_of_two());
const _: () = assert!(size_of::<Node>() <= SMALLEST && align_of::<Node>() <= SMALLEST);

/// What freed blocks are filled with, if the heap does that.
const FREED: u8 = 0xdd;

/// How much memory the heap uses, in bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    /// The memory that is in use now. A request counts with the full size of
    /// its memory, which can be more than the code asked for.
    pub used: usize,
    /// The memory that the heap has taken, which includes free blocks.
    pub taken: usize,
}

/// The heap of the kernel, which Rust's `alloc` library uses. It needs no setup:
/// before the frame allocator is set up, every request is refused as out of
/// memory.
#[cfg(target_os = "none")]
#[global_allocator]
static HEAP: Heap<Kernel> = Heap::new(Kernel, cfg!(feature = "heap-fill"));

/// Returns how much memory the kernel heap uses. Page tables that were added
/// for large requests do not count.
#[cfg(target_os = "none")]
pub fn usage() -> Usage {
    HEAP.usage()
}

/// What a [`Heap`] works with: its memory, and whether it may be used now. The
/// kernel has [`Kernel`]. Unit tests use memory of the host.
///
/// # Safety
///
/// - `frame` returns the start of [`FRAME_SIZE`] bytes, aligned to
///   [`FRAME_SIZE`]. They are valid to read and write, and nothing else uses
///   them, for as long as the machine exists.
/// - Every pointer from `frame` may access the memory of all frames that
///   `frame` returns, not only of its own. In terms of the Rust language, all
///   of them have the same provenance.
/// - `pages` returns the start of `count * FRAME_SIZE` bytes, aligned to
///   [`FRAME_SIZE`]. They are valid to read and write, and nothing else uses
///   them, until they are given to `free_pages`.
/// - `pages_at` returns a pointer to `address` that may access all of the
///   pages that start there, like the pointer that `pages` returned.
///
/// The heap gives pages back by their address, not by the pointer of its
/// caller. That pointer may only be allowed to access a part of them.
unsafe trait Machine {
    /// Takes one frame, for good.
    fn frame(&self) -> Option<NonNull<u8>>;

    /// Takes `count` pages in a row. `count` is not 0.
    fn pages(&self, count: usize) -> Option<NonNull<u8>>;

    /// Returns a pointer to the pages at `address`, which must be the start of
    /// pages from one call of `pages` that were not given back yet.
    fn pages_at(&self, address: usize) -> *mut u8;

    /// Gives pages back.
    ///
    /// # Safety
    ///
    /// `address` must be the start of `count` pages from one call of `pages`
    /// that were not given back yet, and nothing may use them any more.
    unsafe fn free_pages(&self, address: usize, count: usize);

    /// Whether the code runs in an interrupt handler.
    fn in_interrupt(&self) -> bool;
}

/// Large requests have guard pages, so an access right after the last page causes
/// a page fault. It must be the same for taking pages and for giving them back.
#[cfg(target_os = "none")]
const GUARDS: Guards = Guards::Around;

/// The machine that the kernel runs on.
#[cfg(target_os = "none")]
struct Kernel;

#[cfg(target_os = "none")]
// SAFETY:
// - `Frames::into_raw` returns the start of a frame that nothing else uses, and
//   that is never given back. The frame allocator computes every such pointer
//   from its pointer to the direct map, so each may access all frames.
// - `Pages::into_raw` returns the start of mapped, writable pages that nothing
//   else uses until `Pages::from_raw` makes an owner again.
// - The pointer from `Pages::into_raw` has exposed provenance, and so has the
//   one from `pages_at`. The pages are not part of a Rust variable, so both may
//   access all of them.
unsafe impl Machine for Kernel {
    fn frame(&self) -> Option<NonNull<u8>> {
        NonNull::new(frames::allocate().ok()?.into_raw())
    }

    fn pages(&self, count: usize) -> Option<NonNull<u8>> {
        pages::allocate(count, GUARDS).ok().map(Pages::into_raw)
    }

    fn pages_at(&self, address: usize) -> *mut u8 {
        ptr::with_exposed_provenance_mut(address)
    }

    unsafe fn free_pages(&self, address: usize, count: usize) {
        // SAFETY: `pages` got these pages from `into_raw`, with the same guard
        // pages. The caller guarantees that the count is the same, that they
        // were not given back yet, and that nothing uses them any more. The new
        // owner is only dropped, so the bytes need not be initialized.
        drop(unsafe { Pages::from_raw(address as u64, count, GUARDS) });
    }

    fn in_interrupt(&self) -> bool {
        cpu::in_interrupt()
    }
}

/// Which memory a request gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    /// A block of this class.
    Block(usize),
    /// This number of whole pages.
    Pages(usize),
}

impl Place {
    /// Returns the memory for a request, or `None` if the heap does not
    /// support its alignment.
    fn of(layout: Layout) -> Option<Self> {
        if let Some(class) = class_of(layout) {
            return Some(Self::Block(class));
        }
        if layout.align() > FRAME_SIZE {
            return None;
        }
        // No block is large enough, so this is more than one page.
        Some(Self::Pages(layout.size().div_ceil(FRAME_SIZE)))
    }

    /// The size of this memory in bytes.
    const fn size(self) -> usize {
        match self {
            Self::Block(class) => block_size(class),
            Self::Pages(count) => count * FRAME_SIZE,
        }
    }
}

/// Returns the class of the smallest block for a request, or `None` if no
/// block is large enough for its size and its alignment.
fn class_of(layout: Layout) -> Option<usize> {
    // A block is aligned to its size, so it must be at least as large as the
    // alignment.
    let size = layout.size().max(layout.align()).max(SMALLEST);
    if size > LARGEST {
        return None;
    }
    let power = size.next_power_of_two().ilog2();
    Some((power - SMALLEST.ilog2()) as usize)
}

/// The size of the blocks of `class` in bytes.
const fn block_size(class: usize) -> usize {
    SMALLEST << class
}

/// The start of a free block.
struct Node {
    /// The next free block of the same class, or null.
    next: *mut Node,
}

/// A heap. Ferux has one, in a static. Unit tests make their own.
struct Heap<M> {
    machine: M,
    state: SpinLock<State>,
    /// Whether to fill freed blocks with [`FREED`], so that code that still
    /// uses one finds a value that stands out.
    fill_freed: bool,
}

struct State {
    /// The first free block of each class, or null.
    free: [*mut Node; CLASSES],
    /// A pointer from [`Machine::frame`], which may access every frame. Null
    /// until there is a frame.
    base: *mut u8,
    usage: Usage,
}

// SAFETY: The pointers are to free blocks, which only the heap uses, and to
// its frames. The memory there does not belong to a thread.
unsafe impl Send for State {}

impl<M: Machine> Heap<M> {
    const fn new(machine: M, fill_freed: bool) -> Self {
        Self {
            machine,
            state: SpinLock::new(State {
                free: [ptr::null_mut(); CLASSES],
                base: ptr::null_mut(),
                usage: Usage { used: 0, taken: 0 },
            }),
            fill_freed,
        }
    }

    fn usage(&self) -> Usage {
        self.state.lock().usage
    }

    /// Checks that no interrupt handler runs.
    ///
    /// A handler would not wait for the lock forever, because interrupts are off
    /// while the heap is locked. But they are off in the handler too, and it
    /// takes long to get new memory. The same rule for every request makes
    /// mistakes show up early, and not only when a list of blocks is empty.
    fn refuse_interrupts(&self) {
        assert!(
            !self.machine.in_interrupt(),
            "the heap was used in an interrupt handler"
        );
    }

    /// Returns a block of `class`, or null if there is no memory.
    fn allocate_block(&self, class: usize) -> *mut u8 {
        let block = self.state.lock().pop(class);
        if !block.is_null() {
            return block;
        }
        // The lock is free here, so interrupts are not off while the frame is
        // filled with zeros.
        let Some(frame) = self.machine.frame() else {
            return ptr::null_mut();
        };
        let mut state = self.state.lock();
        // SAFETY: `Machine` guarantees that the frame is valid and that
        // nothing else uses it, and that its pointer may access every frame.
        unsafe { state.add_frame(class, frame.as_ptr()) };
        state.pop(class)
    }

    /// Returns the start of `count` pages, or null if there is no memory.
    fn allocate_pages(&self, count: usize) -> *mut u8 {
        // The lock is free here too, because this takes a while.
        let Some(start) = self.machine.pages(count) else {
            return ptr::null_mut();
        };
        let size = Place::Pages(count).size();
        let mut state = self.state.lock();
        state.usage.used += size;
        state.usage.taken += size;
        start.as_ptr()
    }

    /// Gives back pages from `allocate_pages`.
    ///
    /// # Safety
    ///
    /// `address` must be the start of `count` pages from one call of
    /// `allocate_pages` that were not given back yet, and nothing may use them
    /// any more.
    unsafe fn free_pages(&self, address: usize, count: usize) {
        // SAFETY: The caller guarantees the same conditions.
        unsafe { self.machine.free_pages(address, count) };
        let size = Place::Pages(count).size();
        let mut state = self.state.lock();
        state.usage.used -= size;
        state.usage.taken -= size;
    }

    /// Returns the heap's own pointer to memory that is in use. It may access
    /// all of the block or the pages.
    fn pointer_to(&self, place: Place, address: usize) -> *mut u8 {
        match place {
            Place::Block(_) => self.state.lock().base.with_addr(address),
            Place::Pages(_) => self.machine.pages_at(address),
        }
    }
}

impl State {
    /// Takes the first free block of `class`. Returns null if there is none.
    fn pop(&mut self, class: usize) -> *mut u8 {
        let block = self.free[class];
        if block.is_null() {
            return ptr::null_mut();
        }
        // SAFETY: Every block in the list is free, so only the heap uses it,
        // and `push` wrote a node to its start.
        self.free[class] = unsafe { (*block).next };
        self.usage.used += block_size(class);
        block.cast()
    }

    /// Puts a block at the start of the list of `class`.
    ///
    /// # Safety
    ///
    /// `block` must point to a block of this class and be valid for writes to
    /// all of it. Nothing else may use the block, and it must not be in a
    /// list.
    unsafe fn push(&mut self, class: usize, block: *mut Node) {
        let next = self.free[class];
        // SAFETY: The caller guarantees that the block is valid to write and
        // that nothing else uses it. Every block has room for a node and is
        // aligned for it.
        unsafe { block.write(Node { next }) };
        self.free[class] = block;
    }

    /// Splits a frame into free blocks of `class`.
    ///
    /// # Safety
    ///
    /// `frame` must be a pointer from [`Machine::frame`] of the machine of
    /// this heap, which was not added before.
    unsafe fn add_frame(&mut self, class: usize, frame: *mut u8) {
        self.base = frame;
        self.usage.taken += FRAME_SIZE;
        // From the last block to the first, so that they are handed out in the
        // order of their addresses.
        for offset in (0..FRAME_SIZE).step_by(block_size(class)).rev() {
            // SAFETY: The offset is inside the frame.
            let block = unsafe { frame.add(offset) };
            // SAFETY: The size of a frame is a multiple of the block size, and
            // the frame starts at a multiple of it. So this is a whole,
            // aligned block, and the blocks do not overlap. The caller
            // guarantees that the frame is valid to write and that nothing
            // else uses it.
            unsafe { self.push(class, block.cast()) };
        }
    }

    /// Takes back the block of `class` at `address`, and fills it if `fill` is
    /// set.
    ///
    /// # Panics
    ///
    /// If the block is the one that was freed last in its class. Otherwise the
    /// same memory would be handed out twice.
    ///
    /// # Safety
    ///
    /// The address must be that of a block from `pop` with the same class,
    /// which was not freed since then, and nothing may use the block any more.
    unsafe fn free_block(&mut self, class: usize, address: usize, fill: bool) {
        // This panics before anything touches the block.
        assert!(
            address != self.free[class].addr(),
            "the heap block at {address:#x} was freed twice"
        );
        // The caller's pointer may only be allowed to access the bytes that
        // the caller asked for, not the whole block. The heap's own pointer
        // may access all of it.
        let block = self.base.with_addr(address);
        let size = block_size(class);
        if fill {
            // SAFETY: The caller guarantees that this is a block that nothing
            // uses any more. It is in a frame of this heap, and `base` may
            // access all of them.
            unsafe { block.write_bytes(FREED, size) };
        }
        // SAFETY: As above, and the block is not in a list, because it was in
        // use until now.
        unsafe { self.push(class, block.cast()) };
        self.usage.used -= size;
    }
}

// SAFETY: `alloc` returns null or memory that is valid for at least the size
// of the layout and aligned to at least its alignment, because `Place::of`
// takes both into account. Nothing else uses that memory until `dealloc` gets
// it back: a block is in no list while it is in use, and `Machine` guarantees
// the same for pages. `realloc` keeps the contents, and frees the old memory
// only if it returns new memory. Every pointer that it returns may access the
// whole new size, also when the memory stays where it is. In the kernel, a
// panic does not unwind, because code for its target never does. In the unit
// tests it does, but there the heap is not the global allocator.
unsafe impl<M: Machine> GlobalAlloc for Heap<M> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        self.refuse_interrupts();
        match Place::of(layout) {
            Some(Place::Block(class)) => self.allocate_block(class),
            Some(Place::Pages(count)) => self.allocate_pages(count),
            None => ptr::null_mut(),
        }
    }

    unsafe fn dealloc(&self, start: *mut u8, layout: Layout) {
        self.refuse_interrupts();
        let address = start.addr();
        match Place::of(layout).expect("the heap never returned memory for this layout") {
            Place::Block(class) => {
                let mut state = self.state.lock();
                // SAFETY: The caller guarantees that `alloc` or `realloc`
                // returned this memory for the same layout, so it is a block
                // of this class, and that nothing uses it any more.
                unsafe { state.free_block(class, address, self.fill_freed) };
            }
            Place::Pages(count) => {
                // SAFETY: As above, so these are pages from `allocate_pages`
                // with the same count.
                unsafe { self.free_pages(address, count) };
            }
        }
    }

    unsafe fn realloc(&self, start: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        self.refuse_interrupts();
        // SAFETY: The alignment is from a valid layout. The caller guarantees
        // that the new size, rounded up to it, is at most `isize::MAX`.
        let new_layout = unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
        if let Some(place) = Place::of(new_layout)
            && Place::of(layout) == Some(place)
        {
            // The memory stays where it is. `start` may only be allowed to
            // access the old size: a `Vec` made from a `Box<[u8]>` has such a
            // pointer. The new owner needs one that may access all of it.
            return self.pointer_to(place, start.addr());
        }
        // SAFETY: The caller guarantees that the new size is not 0.
        let new_start = unsafe { self.alloc(new_layout) };
        if !new_start.is_null() {
            // SAFETY: Both are valid for the smaller of the two sizes, and
            // they do not overlap, because both are in use. The caller gives
            // up the old memory, which has this layout.
            unsafe {
                ptr::copy_nonoverlapping(start, new_start, layout.size().min(new_size));
                self.dealloc(start, layout);
            }
        }
        new_start
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::ops::Range;
    use core::slice;
    use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};
    use std::collections::BTreeMap;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Mutex;

    #[derive(Clone)]
    #[repr(align(4096))]
    struct Page {
        _bytes: [u8; FRAME_SIZE],
    }

    /// The contents of every byte that no test has changed.
    const OLD: u8 = 0xaa;

    /// The number of pages that a [`TestMachine`] has for large requests.
    const LARGE_PAGES: usize = 64;

    /// A machine with a fixed number of frames.
    struct TestMachine {
        /// The first frame. The type is atomic only so that threads can share
        /// it.
        start: AtomicPtr<u8>,
        /// How often `frame` was called.
        requests: AtomicUsize,
        /// The pages in use for large requests: their address, the pointer to
        /// them, and how many there are. They do not come from the frames.
        large: Mutex<BTreeMap<usize, (AtomicPtr<u8>, usize)>>,
        in_interrupt: AtomicBool,
        // The heap uses these pages through `start`.
        pages: Vec<Page>,
    }

    impl TestMachine {
        fn new(frames: usize) -> Self {
            let page = Page {
                _bytes: [OLD; FRAME_SIZE],
            };
            let mut pages = vec![page; frames];
            Self {
                start: AtomicPtr::new(pages.as_mut_ptr().cast()),
                requests: AtomicUsize::new(0),
                large: Mutex::new(BTreeMap::new()),
                in_interrupt: AtomicBool::new(false),
                pages,
            }
        }
    }

    // SAFETY: `frame` returns each page once, with a pointer to all of them.
    // The pages live as long as the machine, and are used only through these
    // pointers. `pages` returns memory of the standard library, which stays
    // valid until `free_pages`, and `pages_at` returns the same pointer again.
    unsafe impl Machine for TestMachine {
        fn frame(&self) -> Option<NonNull<u8>> {
            let index = self.requests.fetch_add(1, Ordering::Relaxed);
            if index >= self.pages.len() {
                return None;
            }
            let start = self.start.load(Ordering::Relaxed);
            NonNull::new(start.wrapping_add(index * FRAME_SIZE))
        }

        fn pages(&self, count: usize) -> Option<NonNull<u8>> {
            let mut large = self.large.lock().unwrap();
            let used: usize = large.values().map(|(_, count)| count).sum();
            if count > LARGE_PAGES - used {
                return None;
            }
            // SAFETY: The heap asks for at least one page, so the size is not
            // 0.
            let start = unsafe { std::alloc::alloc(layout(count * FRAME_SIZE, FRAME_SIZE)) };
            let start = NonNull::new(start)?;
            let pointer = AtomicPtr::new(start.as_ptr());
            large.insert(start.addr().get(), (pointer, count));
            Some(start)
        }

        fn pages_at(&self, address: usize) -> *mut u8 {
            let large = self.large.lock().unwrap();
            let (start, _) = &large[&address];
            start.load(Ordering::Relaxed)
        }

        unsafe fn free_pages(&self, address: usize, count: usize) {
            let removed = self.large.lock().unwrap().remove(&address);
            let (start, pages) = removed.expect("the pages are in use");
            assert_eq!(count, pages, "all pages are given back");
            let layout = layout(count * FRAME_SIZE, FRAME_SIZE);
            // SAFETY: The pages are from `pages` with this count, which used
            // the same layout. The caller guarantees that nothing uses them.
            unsafe { std::alloc::dealloc(start.into_inner(), layout) };
        }

        fn in_interrupt(&self) -> bool {
            self.in_interrupt.load(Ordering::Relaxed)
        }
    }

    fn layout(size: usize, align: usize) -> Layout {
        Layout::from_size_align(size, align).unwrap()
    }

    /// The size of the memory that the heap uses for a request.
    fn full_size(layout: Layout) -> usize {
        Place::of(layout).unwrap().size()
    }

    /// A heap with `frames` frames for blocks.
    fn heap_with(frames: usize) -> Heap<TestMachine> {
        Heap::new(TestMachine::new(frames), false)
    }

    /// Whether every byte is `value`. Comparing whole slices is much faster
    /// under Miri than a loop over the bytes.
    fn filled(bytes: &[u8], value: u8) -> bool {
        bytes
            .chunks(FRAME_SIZE)
            .all(|chunk| *chunk == [value; FRAME_SIZE][..chunk.len()])
    }

    /// Memory from a heap, with one owner. All of its bytes are `value`.
    struct Owned<'a> {
        heap: &'a Heap<TestMachine>,
        start: *mut u8,
        layout: Layout,
        value: u8,
    }

    impl<'a> Owned<'a> {
        /// Allocates memory and fills it with `value`.
        fn new(heap: &'a Heap<TestMachine>, size: usize, align: usize, value: u8) -> Option<Self> {
            let layout = layout(size, align);
            assert!(size > 0);
            // SAFETY: The size is not 0.
            let start = unsafe { heap.alloc(layout) };
            if start.is_null() {
                return None;
            }
            // SAFETY: The heap returned memory of this size.
            unsafe { start.write_bytes(value, size) };
            Some(Self {
                heap,
                start,
                layout,
                value,
            })
        }

        /// Allocates memory that the heap fills with zeros.
        fn zeroed(heap: &'a Heap<TestMachine>, size: usize, align: usize) -> Option<Self> {
            let layout = layout(size, align);
            assert!(size > 0);
            // SAFETY: The size is not 0.
            let start = unsafe { heap.alloc_zeroed(layout) };
            if start.is_null() {
                return None;
            }
            Some(Self {
                heap,
                start,
                layout,
                value: 0,
            })
        }

        /// Changes the size, and fills any new bytes with the value. Returns
        /// `false` if there is no memory. Then nothing has changed.
        fn resize(&mut self, size: usize) -> bool {
            let new_layout = layout(size, self.layout.align());
            assert!(size > 0);
            // SAFETY: The memory is from this heap with this layout. The new
            // size is not 0, and `layout` checked that it is not too large.
            let start = unsafe { self.heap.realloc(self.start, self.layout, size) };
            if start.is_null() {
                return false;
            }
            let old_size = self.layout.size();
            if size > old_size {
                // SAFETY: The heap returned memory of the new size.
                unsafe { start.add(old_size).write_bytes(self.value, size - old_size) };
            }
            self.start = start;
            self.layout = new_layout;
            true
        }

        /// Makes the pointer valid only for the bytes that were asked for, as
        /// the pointer of a `Box<[u8]>` is. Miri checks this.
        fn narrow(&mut self) {
            // SAFETY: The memory is valid for this size and initialized. Only
            // this value uses it, and it is borrowed mutably.
            let bytes = unsafe { slice::from_raw_parts_mut(self.start, self.layout.size()) };
            self.start = bytes.as_mut_ptr();
        }

        /// Whether every byte still has the value.
        fn is_intact(&self) -> bool {
            // SAFETY: The memory is valid for this size and initialized. Only
            // this value uses it, and it is borrowed.
            let bytes = unsafe { slice::from_raw_parts(self.start, self.layout.size()) };
            filled(bytes, self.value)
        }

        /// The addresses of all of the memory, with the part that was not
        /// asked for.
        fn addresses(&self) -> Range<usize> {
            let start = self.start.addr();
            start..start + full_size(self.layout)
        }

        /// Whether the memory is aligned and shares no byte with `others`.
        fn is_separate(&self, others: &[Self]) -> bool {
            let own = self.addresses();
            own.start.is_multiple_of(self.layout.align())
                && others.iter().all(|other| {
                    let other = other.addresses();
                    own.end <= other.start || other.end <= own.start
                })
        }
    }

    impl Drop for Owned<'_> {
        fn drop(&mut self) {
            // SAFETY: The memory is from this heap with this layout, and
            // nothing uses it after this.
            unsafe { self.heap.dealloc(self.start, self.layout) };
        }
    }

    #[test]
    fn requests_get_the_smallest_block_that_fits() {
        let class = |size, align| class_of(layout(size, align));
        assert_eq!(class(0, 1), Some(0));
        assert_eq!(class(1, 1), Some(0));
        assert_eq!(class(8, 8), Some(0));
        assert_eq!(class(9, 1), Some(1));
        assert_eq!(class(1, 64), Some(3), "for the alignment");
        assert_eq!(class(0, 64), Some(3));
        assert_eq!(class(65, 64), Some(4));
        assert_eq!(class(2049, 1), Some(9));
        assert_eq!(class(1, 4096), Some(9));
        assert_eq!(class(4096, 4096), Some(9));
        assert_eq!(class(4097, 1), None);
        assert_eq!(class(isize::MAX as usize, 1), None);
        assert_eq!(class(1, 8192), None);
        assert_eq!(class(0, 1 << 63), None);

        assert_eq!(block_size(0), SMALLEST);
        assert_eq!(block_size(CLASSES - 1), LARGEST);
        for size in SMALLEST..=LARGEST {
            let block = block_size(class(size, 1).unwrap());
            assert!(size <= block && block < 2 * size, "{size}");
        }
    }

    #[test]
    fn requests_larger_than_a_block_get_whole_pages() {
        let place = |size, align| Place::of(layout(size, align));
        assert_eq!(place(0, 1), Some(Place::Block(0)));
        assert_eq!(place(4096, 1), Some(Place::Block(CLASSES - 1)));
        assert_eq!(place(4097, 1), Some(Place::Pages(2)));
        assert_eq!(place(8192, 4096), Some(Place::Pages(2)));
        assert_eq!(place(8193, 8), Some(Place::Pages(3)));
        assert_eq!(place(isize::MAX as usize, 1), Some(Place::Pages(1 << 51)));
        assert_eq!(place(1, 8192), None);
        assert_eq!(place(1 << 21, 1 << 21), None);
        assert_eq!(Place::Pages(3).size(), 3 * FRAME_SIZE);
    }

    #[test]
    fn every_class_uses_whole_frames_without_gaps() {
        for size in (0..CLASSES).map(block_size) {
            let heap = heap_with(2);
            let blocks: Vec<_> = (0..FRAME_SIZE / size)
                .map(|_| Owned::new(&heap, size, size, 1).unwrap())
                .collect();
            let one_frame = Usage {
                used: FRAME_SIZE,
                taken: FRAME_SIZE,
            };
            assert_eq!(heap.usage(), one_frame);
            assert!(blocks[0].start.addr().is_multiple_of(FRAME_SIZE));
            assert!(
                blocks
                    .windows(2)
                    .all(|pair| pair[0].addresses().end == pair[1].addresses().start)
            );
            assert!(blocks.iter().all(Owned::is_intact));

            let next = Owned::new(&heap, size, size, 2).unwrap();
            assert!(next.is_separate(&blocks));
            assert_eq!(heap.usage().taken, 2 * FRAME_SIZE);
            drop(next);
            drop(blocks);
            let all_free = Usage {
                used: 0,
                taken: 2 * FRAME_SIZE,
            };
            assert_eq!(heap.usage(), all_free);
        }
    }

    #[test]
    fn every_alignment_up_to_a_frame_works() {
        let heap = heap_with(CLASSES);
        for align in (0..=12).map(|power| 1 << power) {
            for size in [1, align, align + 1] {
                let memory = Owned::new(&heap, size, align, 1).unwrap();
                assert!(memory.is_separate(&[]), "{size} bytes, aligned to {align}");
            }
        }
        let before = heap.usage();
        assert!(Owned::new(&heap, 1, 2 * FRAME_SIZE, 1).is_none());
        assert!(Owned::new(&heap, 8 * FRAME_SIZE, 1 << 21, 1).is_none());
        assert_eq!(heap.usage(), before);
    }

    #[test]
    fn freed_blocks_are_used_again() {
        let heap = heap_with(1);
        for _ in 0..3 {
            let blocks: Vec<_> = (0..4)
                .map(|value| Owned::new(&heap, 1000, 8, value).unwrap())
                .collect();
            assert!(blocks.iter().all(Owned::is_intact));
            assert!(Owned::new(&heap, 1000, 8, 4).is_none());
        }
        let free = Usage {
            used: 0,
            taken: FRAME_SIZE,
        };
        assert_eq!(heap.usage(), free);
    }

    #[test]
    fn zeroed_memory_is_zeroed_every_time() {
        let heap = heap_with(2);
        for size in [24, FRAME_SIZE, FRAME_SIZE + 1] {
            for _ in 0..2 {
                assert!(Owned::zeroed(&heap, size, 8).unwrap().is_intact());
                drop(Owned::new(&heap, size, 8, 0xff));
            }
        }
    }

    #[test]
    fn resizing_keeps_the_contents_and_moves_only_if_needed() {
        let heap = heap_with(CLASSES);
        let mut memory = Owned::new(&heap, 100, 8, 7).unwrap();
        for (size, moves) in [
            (128, false),
            (65, false),
            (129, true),
            (64, true),
            (FRAME_SIZE, true),
            (FRAME_SIZE + 1, true),
            (2 * FRAME_SIZE, false),
            (3 * FRAME_SIZE, true),
            (2 * FRAME_SIZE + 1, false),
            // Two pages are enough now, so the third one must not stay behind.
            (FRAME_SIZE + 1, true),
            (10, true),
        ] {
            let before = memory.start;
            assert!(memory.resize(size));
            assert_eq!(memory.start != before, moves, "to {size} bytes");
            assert!(memory.is_intact());
            assert_eq!(heap.usage().used, memory.addresses().len());
        }
    }

    /// Without Miri, this test checks little: it is about which memory a
    /// pointer may access.
    #[test]
    fn a_pointer_to_only_the_requested_bytes_is_enough() {
        let heap = heap_with(4);
        for (size, whole) in [(1, 8), (100, 128), (FRAME_SIZE + 1, 2 * FRAME_SIZE)] {
            let mut memory = Owned::new(&heap, size, 1, 1).unwrap();
            memory.narrow();
            // Stays where it is, and writes the rest of the memory.
            assert!(memory.resize(whole));
            memory.narrow();
            assert!(memory.resize(whole + 1), "moves");
            assert!(memory.is_intact());
            drop(memory);

            // Freeing may write past the bytes that were asked for.
            let mut memory = Owned::new(&heap, size, 1, 2).unwrap();
            memory.narrow();
            drop(memory);
            assert!(Owned::new(&heap, whole, 1, 3).unwrap().is_intact());
        }
    }

    #[test]
    fn large_requests_get_pages_and_give_them_back() {
        let heap = heap_with(0);
        let memory = Owned::new(&heap, FRAME_SIZE + 1, 8, 1).unwrap();
        let pages = Usage {
            used: 2 * FRAME_SIZE,
            taken: 2 * FRAME_SIZE,
        };
        assert_eq!(heap.usage(), pages);
        assert!(Owned::new(&heap, LARGE_PAGES * FRAME_SIZE, 8, 1).is_none());
        assert!(Owned::new(&heap, isize::MAX as usize, 1, 1).is_none());
        assert_eq!(heap.usage(), pages);
        assert!(memory.is_intact());
        drop(memory);
        assert_eq!(heap.usage(), Usage::default());
        assert!(Owned::new(&heap, LARGE_PAGES * FRAME_SIZE, 8, 1).is_some());
    }

    #[test]
    fn running_out_of_memory_is_an_error_at_every_step() {
        for frames in 0..=CLASSES {
            let heap = heap_with(frames);
            // The first block of each class needs a frame.
            let blocks: Vec<_> = (0..CLASSES)
                .map(|class| Owned::new(&heap, block_size(class), 1, class as u8))
                .collect();
            for (class, block) in blocks.iter().enumerate() {
                assert_eq!(block.is_some(), class < frames, "class {class}");
            }
            assert!(blocks.iter().flatten().all(Owned::is_intact));
            assert_eq!(heap.usage().taken, frames * FRAME_SIZE);
        }
    }

    #[test]
    fn a_failed_resize_changes_nothing() {
        let heap = heap_with(1);
        let mut memory = Owned::new(&heap, 100, 8, 1).unwrap();
        let (start, usage) = (memory.start, heap.usage());
        assert!(!memory.resize(FRAME_SIZE), "no frame for this class");
        assert!(!memory.resize(10), "a smaller class needs a frame too");
        assert!(!memory.resize(isize::MAX as usize - 7), "too large");
        assert!(memory.is_intact());
        assert_eq!((memory.start, heap.usage()), (start, usage));

        let mut memory = Owned::new(&heap, 2 * FRAME_SIZE, 8, 2).unwrap();
        let (start, usage) = (memory.start, heap.usage());
        assert!(!memory.resize(10), "no frame for the block");
        assert!(!memory.resize((LARGE_PAGES + 1) * FRAME_SIZE));
        assert!(memory.is_intact());
        assert_eq!((memory.start, heap.usage()), (start, usage));
    }

    #[test]
    #[should_panic(expected = "was freed twice")]
    fn freeing_a_block_twice_in_a_row_panics() {
        let heap = heap_with(1);
        let block = Owned::new(&heap, 24, 8, 1).unwrap();
        // SAFETY: The block is from this heap with this layout. Dropping
        // `block` breaks the rules on purpose, because it frees the block a
        // second time. The heap panics before it touches the block.
        unsafe { heap.dealloc(block.start, block.layout) };
        drop(block);
    }

    #[test]
    fn freed_blocks_are_filled_only_when_asked() {
        const SIZE: usize = 64;
        const NODE: usize = size_of::<Node>();
        for (fill, expected) in [(false, 1), (true, FREED)] {
            let heap = Heap::new(TestMachine::new(1), fill);
            let block = Owned::new(&heap, SIZE, 8, 1).unwrap();
            let start = block.start;
            drop(block);
            // SAFETY: The pointer is to a page that `heap` owns. The block is
            // free, and the heap does not run while the slice is in use.
            let rest = unsafe { slice::from_raw_parts(start.add(NODE), SIZE - NODE) };
            assert!(filled(rest, expected));
            let again = Owned::new(&heap, SIZE, 8, 2).unwrap();
            assert_eq!(again.start, start);
            assert!(again.is_intact());
        }
    }

    #[test]
    fn interrupt_handlers_are_refused() {
        let heap = heap_with(1);
        let mut memory = Owned::new(&heap, 100, 8, 1).unwrap();
        let before = heap.usage();
        let refused = |call: &mut dyn FnMut()| {
            heap.machine.in_interrupt.store(true, Ordering::Relaxed);
            let message = catch_unwind(AssertUnwindSafe(call)).unwrap_err();
            heap.machine.in_interrupt.store(false, Ordering::Relaxed);
            assert_eq!(
                message.downcast_ref::<&str>(),
                Some(&"the heap was used in an interrupt handler")
            );
            assert_eq!(heap.usage(), before);
        };
        refused(&mut || drop(Owned::new(&heap, 100, 8, 2)));
        refused(&mut || drop(Owned::new(&heap, FRAME_SIZE + 1, 8, 2)));
        refused(&mut || {
            memory.resize(101);
        });
        refused(&mut || {
            // SAFETY: The memory is from this heap with this layout. The heap
            // panics before it takes the memory back, so `memory` can still
            // use it.
            unsafe { heap.dealloc(memory.start, memory.layout) };
        });
        assert!(memory.is_intact());
        assert!(memory.resize(101), "the heap works again");
    }

    /// Makes many requests in an order that looks random but is the same in
    /// every run. Checks them against a list of what is in use.
    #[test]
    fn many_requests_never_share_memory() {
        const ROUNDS: usize = if cfg!(miri) { 400 } else { 20_000 };
        // With this limit, the memory is always enough: 25 blocks of the
        // largest class, and so on down, need 56 frames.
        const MOST: usize = 24;
        let heap = Heap::new(TestMachine::new(56), true);
        let mut held: Vec<Owned> = Vec::new();
        let mut seed = 1u64;
        // A linear congruential generator, with the constants of MMIX.
        let mut random = |limit: usize| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as usize % limit
        };
        for round in 0..ROUNDS {
            // Small sizes are as likely as large ones, up to two pages.
            let limit = 1 << random(14);
            let size = 1 + random(limit);
            match random(3) {
                0 if !held.is_empty() => {
                    let memory = held.swap_remove(random(held.len()));
                    assert!(memory.is_intact());
                }
                1 if !held.is_empty() => {
                    let mut memory = held.swap_remove(random(held.len()));
                    assert!(memory.resize(size));
                    assert!(memory.is_intact() && memory.is_separate(&held));
                    held.push(memory);
                }
                _ if held.len() < MOST => {
                    let align = 1 << random(13);
                    let memory = Owned::new(&heap, size, align, round as u8).unwrap();
                    assert!(memory.is_separate(&held));
                    held.push(memory);
                }
                _ => {}
            }
            let used: usize = held.iter().map(|memory| memory.addresses().len()).sum();
            assert_eq!(heap.usage().used, used);
        }
        assert!(held.iter().all(Owned::is_intact));
        drop(held);
        let free = Usage {
            used: 0,
            taken: heap.machine.requests.load(Ordering::Relaxed) * FRAME_SIZE,
        };
        assert_eq!(heap.usage(), free);
    }

    #[test]
    fn threads_never_get_the_same_memory() {
        const ROUNDS: usize = if cfg!(miri) { 50 } else { 5_000 };
        const THREADS: usize = 4;
        // A thread has at most two blocks, so a class never needs more frames
        // than this, even if all of them are in the same class.
        let heap = heap_with(2 * THREADS * CLASSES);
        std::thread::scope(|scope| {
            for thread in 0..THREADS {
                let heap = &heap;
                scope.spawn(move || {
                    // Each block stays in use for a while, so the other
                    // threads have time to break it.
                    let mut previous: Option<Owned> = None;
                    for round in 0..ROUNDS {
                        let size = 1 << (round % 14);
                        let memory = Owned::new(heap, size, 1, thread as u8).unwrap();
                        assert!(previous.as_ref().is_none_or(Owned::is_intact));
                        previous = Some(memory);
                    }
                });
            }
        });
        assert_eq!(heap.usage().used, 0);
    }
}
