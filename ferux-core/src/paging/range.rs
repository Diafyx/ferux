//! A range of kernel addresses whose pages can be mapped and unmapped while
//! the kernel runs.
//!
//! [`PageRange`] knows which addresses are free. A [`Region`] owns some of
//! them, and the frames that they lead to. The code works on every [`Machine`]:
//! the real one, and the one in unit tests, which has page tables in ordinary
//! memory and a list in place of the TLB.
//!
//! # The order of the steps
//!
//! A frame must not be free while the CPU can still reach it through an old
//! translation. So [`PageRange::unmap`], the only place that unmaps, first
//! clears the entries, then flushes the pages, and only then frees the frames.
//! The addresses become free last, when their entries are empty again.
//!
//! # Page tables
//!
//! A page table that was added stays, also when it maps nothing any more. So
//! the CPU can never hold a cached pointer to a table that was freed. The
//! next request for the same addresses uses the table again.
//!
//! # Locks
//!
//! There are three: for the addresses, for the page tables, and the one inside
//! the frame allocator. The frame allocator may be called with the page tables
//! locked, never the other way around. The lock of the addresses is never held
//! together with another one.

use core::mem;
use core::ops::Range;

use super::PAGE_SIZE;
use super::entry::{ADDRESS, Access, Cache, LARGE, PRESENT, Size, leaf, table_entry};
use super::walk::{EditTables, table_index, walk};
use crate::bitmap::Bitmap;
use crate::frames::{FrameAllocator, OutOfFrames};
use crate::sync::SpinLock;

/// How many pages are unmapped with the page tables locked once. Interrupts
/// are off during that time.
const GROUP: usize = 64;

/// Why pages could not be allocated. Everything that was done for the request
/// is undone, except that new page tables stay for the next one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// There are not enough free frames for the pages and their page tables.
    OutOfFrames,
    /// There are not enough free addresses in a row. Before
    /// [`paging::init`](super::init), there are none.
    OutOfAddresses,
}

impl From<OutOfFrames> for Error {
    fn from(_: OutOfFrames) -> Self {
        Self::OutOfFrames
    }
}

/// Whether pages have *guard pages*: addresses next to them that stay unmapped,
/// so that an access past the end causes a page fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Guards {
    /// No guard pages. Other pages may come right before and after.
    None,
    /// One guard page before the first page, and one after the last.
    Around,
}

impl Guards {
    /// The number of guard pages on each side.
    const fn on_each_side(self) -> usize {
        match self {
            Self::None => 0,
            Self::Around => 1,
        }
    }
}

/// Page tables that the CPU uses.
///
/// # Safety
///
/// Once `flush` has returned, the CPU must not use an old translation of the
/// page. [`PageRange`] frees the memory of the page after that.
pub(super) unsafe trait LiveTables: EditTables {
    /// Removes the translation of the page at `address` from the TLB, and
    /// everything from the CPU's caches of the upper levels.
    fn flush(&mut self, address: u64);
}

/// What a [`PageRange`] works with.
///
/// # Safety
///
/// - `START` must be the start of a page.
/// - `with_tables` must pass the tables that the CPU uses, and nothing else may
///   change them while `f` runs.
/// - `frames` must always return the same allocator, because the frames go back
///   to it. The tables must reach its frames, because new page tables are in
///   them.
pub(super) unsafe trait Machine {
    /// The address of the first page in the range.
    const START: u64;

    type Tables: LiveTables;

    /// Locks the page tables, and calls `f` with them and the physical address
    /// of the top-level table.
    fn with_tables<R>(&self, f: impl FnOnce(&mut Self::Tables, u64) -> R) -> R;

    /// Where the frames for pages and page tables come from.
    fn frames(&self) -> &FrameAllocator;
}

/// A range of addresses with room for `WORDS * 64` pages.
///
/// The kernel's range is a static. An empty one holds only zeros, so it takes
/// no space in the kernel file.
pub(super) struct PageRange<M, const WORDS: usize> {
    /// The free pages, by their number in the range.
    addresses: SpinLock<Bitmap<[u64; WORDS]>>,
    machine: M,
}

impl<M: Machine, const WORDS: usize> PageRange<M, WORDS> {
    /// The number of pages in the range.
    const PAGES: usize = WORDS * u64::BITS as usize;

    /// Creates a range in which no address is free yet.
    pub(super) const fn new(machine: M) -> Self {
        Self {
            addresses: SpinLock::new(Bitmap::empty()),
            machine,
        }
    }

    /// Makes all addresses free. Call it once, when the page tables have the
    /// level 3 table for the range.
    pub(super) fn open(&self) {
        self.addresses.lock().release(0..Self::PAGES);
    }

    /// Allocates `count` pages in a row, filled with zeros.
    ///
    /// # Panics
    ///
    /// If `count` is 0.
    pub(super) fn allocate(
        &self,
        count: usize,
        guards: Guards,
    ) -> Result<Region<'_, M, WORDS>, Error> {
        assert!(count > 0, "a request needs at least one page");
        // From here on, dropping the region undoes everything.
        let mut region = Region {
            range: self,
            first: self.reserve(count, guards)?,
            count,
            guards,
            mapped: 0,
        };
        // A request that cannot succeed must not take all free frames first.
        if count > self.machine.frames().counts().free {
            return Err(Error::OutOfFrames);
        }
        while region.mapped < count {
            region.map_next()?;
        }
        Ok(region)
    }

    /// Maps one page of device registers, uncached, writable and not executable,
    /// with guard pages. Returns its address. The page stays for the rest of
    /// the run.
    ///
    /// # Safety
    ///
    /// `physical` must be the address of a page that is not memory which Rust
    /// code uses, and that the direct map does not have.
    pub(super) unsafe fn map_device(&self, physical: u64) -> Result<u64, Error> {
        let page = self.reserve(1, Guards::Around)?;
        let entry = leaf(physical, Access::Writable, Cache::Uncached, Size::Small);
        // SAFETY: The page was reserved above. The caller guarantees that no
        // Rust code uses the memory behind it, and that the direct map does not
        // have it.
        let mapped = unsafe { self.map(page, entry) };
        if mapped.is_err() {
            self.release(page, 1, Guards::Around);
        }
        // Only an address leaves this function, not a `Region`. A region would
        // give the page to the frame allocator when it is dropped.
        mapped.map(|()| Self::address(page))
    }

    /// Takes the addresses for `count` pages and their guard pages. Returns the
    /// number of the first page after the guard page.
    fn reserve(&self, count: usize, guards: Guards) -> Result<usize, Error> {
        let guard = guards.on_each_side();
        count
            .checked_add(2 * guard)
            .and_then(|reserved| self.addresses.lock().allocate(reserved, 1))
            .map(|first| first + guard)
            .ok_or(Error::OutOfAddresses)
    }

    /// Gives back the addresses that `reserve` returned `first` for. Their
    /// page table entries must be empty.
    fn release(&self, first: usize, count: usize, guards: Guards) {
        let guard = guards.on_each_side();
        let reserved = first - guard..first + count + guard;
        self.addresses.lock().release(reserved);
    }

    /// The address of a page, by its number in the range.
    fn address(page: usize) -> u64 {
        M::START + page as u64 * PAGE_SIZE
    }

    /// Maps the page with number `page`, and adds the page tables that it
    /// needs. If there is no frame for one of them, the page is not mapped.
    ///
    /// # Panics
    ///
    /// If something is mapped there already.
    ///
    /// # Safety
    ///
    /// - The caller must have reserved the page.
    /// - `entry` must map memory that nothing else uses until the page is
    ///   unmapped, and that the direct map has only with the same caching type,
    ///   or not at all.
    unsafe fn map(&self, page: usize, entry: u64) -> Result<(), Error> {
        let frames = self.machine.frames();
        self.machine.with_tables(|tables, root| {
            // SAFETY: The caller guarantees the conditions for the entry.
            // `with_tables` passes the tables that the CPU uses.
            unsafe { set_entry(tables, root, Self::address(page), entry, frames) }
        })?;
        Ok(())
    }

    /// Unmaps `pages`, at most [`GROUP`] of them, and gives their frames back
    /// to the frame allocator.
    ///
    /// # Panics
    ///
    /// If one of them is not mapped.
    ///
    /// # Safety
    ///
    /// Each page must be mapped to a frame that [`Region::map_next`] took from
    /// the frame allocator, and nothing may use its memory any more.
    unsafe fn unmap(&self, pages: Range<usize>) {
        let mut frames = [0; GROUP];
        let frames = &mut frames[..pages.len()];
        self.machine.with_tables(|tables, root| {
            for (page, frame) in pages.clone().zip(&mut *frames) {
                // SAFETY: The caller guarantees that nothing uses the page.
                // `with_tables` passes the tables that the CPU uses.
                *frame = unsafe { clear_entry(tables, root, Self::address(page)) };
            }
            for page in pages.clone() {
                tables.flush(Self::address(page));
            }
            // Once Ferux runs on more than one CPU core, all others have to
            // flush the pages here too, before the first frame is freed.
        });
        for &frame in &*frames {
            // SAFETY: `map_next` forgot the owner of this frame when it wrote
            // the entry, and `clear_entry` took it out of the entry, so it is
            // freed once. No entry leads to the frame any more, and the CPU
            // has no old translation to it. The caller guarantees that nothing
            // uses its memory.
            unsafe { self.machine.frames().free(frame) };
        }
    }
}

/// Pages in a [`PageRange`], with one owner. Dropping it unmaps them and gives
/// back the frames, then the addresses.
pub(super) struct Region<'a, M: Machine, const WORDS: usize> {
    range: &'a PageRange<M, WORDS>,
    /// The number of the first page. With guard pages, the one before it
    /// belongs to the region too.
    first: usize,
    /// The number of pages, without the guard pages.
    count: usize,
    guards: Guards,
    /// How many pages are mapped, from the first one on. It is less than
    /// `count` only while the region is made or dropped.
    mapped: usize,
}

impl<'a, M: Machine, const WORDS: usize> Region<'a, M, WORDS> {
    /// The address of the first page.
    pub(super) fn address(&self) -> u64 {
        PageRange::<M, WORDS>::address(self.first)
    }

    /// The number of pages, without the guard pages.
    pub(super) fn count(&self) -> usize {
        self.count
    }

    /// Maps the next page to a new frame, writable and not executable.
    fn map_next(&mut self) -> Result<(), Error> {
        // The page tables are not locked while the frame is filled with zeros,
        // so interrupts are not off for that time.
        let frame = self.range.machine.frames().allocate(1, 1)?;
        let entry = leaf(
            frame.physical_address(),
            Access::Writable,
            Cache::WriteBack,
            Size::Small,
        );
        // SAFETY: The region has reserved the page. Nothing else uses the
        // frame, because `frame` is its only owner, and is forgotten below.
        // The direct map has it as write-back too.
        unsafe { self.range.map(self.first + self.mapped, entry)? };
        // From now on, the page table entry is the only record of the frame.
        mem::forget(frame);
        self.mapped += 1;
        Ok(())
    }

    /// Gives up the region without unmapping it, and returns the address of its
    /// first page. [`Region::from_raw`] takes it back.
    pub(super) fn into_raw(self) -> u64 {
        let address = self.address();
        mem::forget(self);
        address
    }

    /// Makes a region from an address that [`Region::into_raw`] returned.
    ///
    /// # Panics
    ///
    /// If the address is not the start of a page in the range.
    ///
    /// # Safety
    ///
    /// `address` must be from `into_raw` of a region of `range`, with the same
    /// `count` and `guards`, and not have been given back since. Nothing may
    /// use the memory any more, except through the new region.
    pub(super) unsafe fn from_raw(
        range: &'a PageRange<M, WORDS>,
        address: u64,
        count: usize,
        guards: Guards,
    ) -> Self {
        let size = PageRange::<M, WORDS>::PAGES as u64 * PAGE_SIZE;
        let first = address
            .checked_sub(M::START)
            .filter(|&offset| offset < size && offset.is_multiple_of(PAGE_SIZE))
            .map(|offset| (offset / PAGE_SIZE) as usize)
            .expect("the address is not a page of kernel memory");
        Self {
            range,
            first,
            count,
            guards,
            mapped: count,
        }
    }
}

impl<M: Machine, const WORDS: usize> Drop for Region<'_, M, WORDS> {
    fn drop(&mut self) {
        while self.mapped > 0 {
            let start = self.mapped.saturating_sub(GROUP);
            let pages = self.first + start..self.first + self.mapped;
            // SAFETY: `map_next` mapped these pages, for this region or for the
            // one that `into_raw` gave up. Access to their memory borrows the
            // region. The caller of `from_raw` guarantees that access through
            // the pointer from `into_raw` is over. So nothing uses the memory
            // any more.
            unsafe { self.range.unmap(pages) };
            self.mapped = start;
        }
        self.range.release(self.first, self.count, self.guards);
    }
}

/// Writes the page table entry for the page at `address`, and first adds the
/// tables on the way that do not exist yet.
///
/// # Panics
///
/// If the entry is not empty.
///
/// # Safety
///
/// As for [`PageRange::map`]. `root` must be the top-level table that the CPU
/// uses, and `tables` must read and change its hierarchy.
unsafe fn set_entry(
    tables: &mut impl LiveTables,
    root: u64,
    address: u64,
    entry: u64,
    frames: &FrameAllocator,
) -> Result<(), OutOfFrames> {
    // SAFETY: The caller guarantees the conditions for `root` and `tables`.
    let table = unsafe { page_table(tables, root, address, frames)? };
    let index = table_index(address, 1);
    // SAFETY: `page_table` returned the page table on the way to `address`, and
    // `table_index` returns less than 512.
    let old = unsafe { tables.read(table, index) };
    assert!(old == 0, "the page at {address:#x} is mapped already");
    // SAFETY: As above. The entry was empty, so the write takes no memory away
    // from other code. The caller guarantees that the new page is sound.
    unsafe { tables.write(table, index, entry) };
    // This needs no flush. The CPU never caches an entry that is not present
    // (Intel SDM, Volume 3A, "Optional Invalidation"), and `unmap` has flushed
    // what was here before.
    Ok(())
}

/// Empties the page table entry for the page at `address`, and returns the
/// physical address that it had. The caller has to flush the page.
///
/// # Panics
///
/// If the page is not mapped.
///
/// # Safety
///
/// No code may use the page any more. `root` and `tables` are as for
/// [`set_entry`].
unsafe fn clear_entry(tables: &mut impl LiveTables, root: u64, address: u64) -> u64 {
    let table = walk(tables, root, address, 1).expect("mapped kernel memory has a page table");
    let index = table_index(address, 1);
    // SAFETY: `walk` returned the page table on the way to `address`, and
    // `table_index` returns less than 512.
    let entry = unsafe { tables.read(table, index) };
    assert!(
        entry & PRESENT != 0,
        "the page at {address:#x} is not mapped"
    );
    // SAFETY: As above. An empty entry maps nothing, and the caller guarantees
    // that no code uses the page.
    unsafe { tables.write(table, index, 0) };
    entry & ADDRESS
}

/// Returns the page table for `address`, and adds the tables at level 2 and 1
/// that do not exist yet.
///
/// The table at level 3 must exist. [`super::init`] makes it, and after that,
/// no entry of the top-level table ever changes.
///
/// # Safety
///
/// `root` and `tables` are as for [`set_entry`].
unsafe fn page_table(
    tables: &mut impl LiveTables,
    root: u64,
    address: u64,
    frames: &FrameAllocator,
) -> Result<u64, OutOfFrames> {
    let mut table = walk(tables, root, address, 3).expect("the range has a level 3 table");
    for level in [3, 2] {
        let index = table_index(address, level);
        // SAFETY: `table` is from `walk`, or from an entry of the level above
        // that points to a table. An index is less than 512.
        let entry = unsafe { tables.read(table, index) };
        table = if entry == 0 {
            let frame = frames.allocate(1, 1)?;
            let new = frame.physical_address();
            // The page tables own the frame from now on, for good.
            mem::forget(frame);
            // SAFETY: As for the read. The new table is a frame of its own that
            // holds only zeros, so it maps nothing, and nothing was mapped
            // through the empty entry before.
            unsafe { tables.write(table, index, table_entry(new)) };
            new
        } else {
            assert!(
                entry & (PRESENT | LARGE) == PRESENT,
                "the entry {entry:#x} for {address:#x} does not point to a table"
            );
            entry & ADDRESS
        };
    }
    Ok(table)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::super::MappedPage;
    use super::super::entry::NO_EXECUTE;
    use super::super::space::KERNEL_PAGES;
    use super::super::walk::{Tables, find};
    use super::*;
    use crate::frames::fixtures::{SIZE, TestMemory, filled};

    /// The test range has room for 1024 pages, which need two page tables.
    const WORDS: usize = 16;
    const PAGES: usize = WORDS * 64;

    type TestRange<'a> = PageRange<TestMachine<'a>, WORDS>;

    /// A machine whose physical memory is a [`TestMemory`].
    struct TestMachine<'a> {
        frames: &'a FrameAllocator,
        tables: SpinLock<TestTables<'a>>,
    }

    // SAFETY:
    // - `KERNEL_PAGES` starts at the start of a page.
    // - `access` plays the CPU, and uses the same tables. They are locked while
    //   `f` runs.
    // - The allocator never changes, and the tables reach all of its frames.
    unsafe impl<'a> Machine for TestMachine<'a> {
        const START: u64 = KERNEL_PAGES.start;

        type Tables = TestTables<'a>;

        fn with_tables<R>(&self, f: impl FnOnce(&mut TestTables<'a>, u64) -> R) -> R {
            let mut tables = self.tables.lock();
            let root = tables.root;
            f(&mut tables, root)
        }

        fn frames(&self) -> &FrameAllocator {
            self.frames
        }
    }

    /// Something that happened to the page tables.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Event {
        /// This entry was written.
        Write(u64),
        /// The page at this address was flushed.
        Flush(u64),
    }

    impl Event {
        /// Whether a page table was added.
        fn is_new_table(self) -> bool {
            // Only the entry of a page forbids to run code.
            matches!(self, Self::Write(entry) if entry != 0 && entry & NO_EXECUTE == 0)
        }
    }

    /// Page tables in the frames of a [`TestMemory`].
    struct TestTables<'a> {
        frames: &'a FrameAllocator,
        /// Where physical address 0 would be.
        direct_map: *mut u8,
        root: u64,
        /// The translations that the CPU could have cached: the address of a
        /// page, and its physical address.
        tlb: HashMap<u64, u64>,
        /// Every event, and how many frames were free at that time.
        events: Vec<(Event, usize)>,
    }

    // SAFETY: The pointer only leads to the memory of a `TestMemory`, which does
    // not belong to a thread.
    unsafe impl Send for TestTables<'_> {}

    impl TestTables<'_> {
        fn entry(&self, table: u64, index: usize) -> *mut u64 {
            let offset = table as usize + index * size_of::<u64>();
            self.direct_map.wrapping_add(offset).cast()
        }

        /// Accesses the page at `address`, as the CPU does: an old translation
        /// is used as long as it is in the TLB. Returns the memory of the page,
        /// or `None` for a page fault.
        fn access(&mut self, address: u64) -> Option<&mut [u8]> {
            let physical = match self.tlb.get(&address) {
                Some(&physical) => physical,
                None => {
                    let page = find(self, self.root, address)?;
                    self.tlb.insert(address, page.physical);
                    page.physical
                }
            };
            let start = self.direct_map.wrapping_add(physical as usize);
            // SAFETY: The page tables only map frames of the `TestMemory`, whose
            // memory lives longer and is initialized. The region that the test
            // holds owns the frame, and this is the only code that uses its
            // memory. The result borrows `self`, so there is one at a time.
            Some(unsafe { core::slice::from_raw_parts_mut(start, SIZE as usize) })
        }
    }

    impl Tables for TestTables<'_> {
        unsafe fn read(&self, table: u64, index: usize) -> u64 {
            // SAFETY: The caller guarantees that this is an entry of a page
            // table. All of them are frames of the `TestMemory`, and only this
            // type uses them.
            unsafe { self.entry(table, index).read() }
        }
    }

    impl EditTables for TestTables<'_> {
        unsafe fn write(&mut self, table: u64, index: usize, entry: u64) {
            // SAFETY: As for `read`.
            unsafe { self.entry(table, index).write(entry) };
            let free = self.frames.counts().free;
            self.events.push((Event::Write(entry), free));
        }
    }

    // SAFETY: Old translations are only in `tlb`, and `flush` removes the page
    // from it.
    unsafe impl LiveTables for TestTables<'_> {
        fn flush(&mut self, address: u64) {
            self.tlb.remove(&address);
            let free = self.frames.counts().free;
            self.events.push((Event::Flush(address), free));
        }
    }

    /// Memory in which `free` frames are left once `closed_range` has used it.
    fn memory_with(free: usize) -> TestMemory {
        TestMemory::with_free_frames(free + 2)
    }

    /// A range on a machine with this memory. The table at level 3 exists, but
    /// no address is free yet.
    fn closed_range(memory: &TestMemory) -> TestRange<'_> {
        let mut tables = memory.allocator.allocate(2, 1).unwrap();
        let root = tables.physical_address();
        tables.tables_mut()[0][table_index(KERNEL_PAGES.start, 4)] = table_entry(root + SIZE);
        mem::forget(tables);
        PageRange::new(TestMachine {
            frames: &memory.allocator,
            tables: SpinLock::new(TestTables {
                frames: &memory.allocator,
                direct_map: memory.direct_map(),
                root,
                tlb: HashMap::new(),
                events: Vec::new(),
            }),
        })
    }

    /// The same, after `paging::init` has made the addresses free.
    fn open_range(memory: &TestMemory) -> TestRange<'_> {
        let range = closed_range(memory);
        range.open();
        range
    }

    impl TestRange<'_> {
        fn find(&self, address: u64) -> Option<MappedPage> {
            self.machine
                .with_tables(|tables, root| find(tables, root, address))
        }

        /// Fills a page with `value`.
        fn fill(&self, address: u64, value: u8) {
            let mut tables = self.machine.tables.lock();
            tables.access(address).unwrap().fill(value);
        }

        /// Whether a page holds only `value`.
        fn holds(&self, address: u64, value: u8) -> bool {
            let mut tables = self.machine.tables.lock();
            filled(tables.access(address).unwrap(), value)
        }

        fn take_events(&self) -> Vec<(Event, usize)> {
            mem::take(&mut self.machine.tables.lock().events)
        }

        fn free_addresses(&self) -> usize {
            self.addresses.lock().free()
        }

        /// Takes the first `count` addresses, so the next pages come after
        /// them.
        fn skip(&self, count: usize) {
            assert_eq!(self.reserve(count, Guards::None), Ok(0));
        }
    }

    /// The addresses of all pages of a region.
    fn addresses(region: &Region<'_, TestMachine<'_>, WORDS>) -> Vec<u64> {
        (0..region.count() as u64)
            .map(|page| region.address() + page * PAGE_SIZE)
            .collect()
    }

    #[test]
    fn nothing_can_be_allocated_before_the_range_is_open() {
        let memory = memory_with(4);
        let range = closed_range(&memory);
        let result = range.allocate(1, Guards::None).map(|_| ());
        assert_eq!(result, Err(Error::OutOfAddresses));
        assert!(range.take_events().is_empty());
        range.open();
        assert!(range.allocate(1, Guards::None).is_ok());
    }

    #[test]
    fn pages_are_writable_and_not_executable_and_hold_zeros() {
        let memory = memory_with(6);
        let range = open_range(&memory);
        let region = range.allocate(3, Guards::None).unwrap();
        assert_eq!((region.address(), region.count()), (KERNEL_PAGES.start, 3));
        for address in addresses(&region) {
            let page = range.find(address).unwrap();
            let expected = MappedPage {
                address,
                physical: page.physical,
                size: PAGE_SIZE,
                writable: true,
                executable: false,
                user: false,
                pat_entry: Cache::WriteBack as u8,
            };
            assert_eq!(page, expected);
            assert!(range.holds(address, 0));
        }
    }

    #[test]
    fn every_page_has_its_own_frame() {
        let memory = memory_with(8);
        let range = open_range(&memory);
        let first = range.allocate(3, Guards::None).unwrap();
        let second = range.allocate(3, Guards::None).unwrap();
        let all = [addresses(&first), addresses(&second)].concat();
        for (value, &address) in (1..).zip(&all) {
            range.fill(address, value);
        }
        for (value, &address) in (1..).zip(&all) {
            assert!(range.holds(address, value), "{address:#x}");
        }
    }

    #[test]
    fn a_frame_is_freed_only_after_its_whole_group_is_flushed() {
        for count in [1, GROUP - 1, GROUP, GROUP + 1, 2 * GROUP + 1] {
            let memory = memory_with(count + 2);
            let range = open_range(&memory);
            let region = range.allocate(count, Guards::None).unwrap();
            let addresses = addresses(&region);
            range.take_events();
            drop(region);

            // The groups go from the last page to the first.
            let mut expected = Vec::new();
            let mut free = 0;
            let mut rest = &addresses[..];
            while !rest.is_empty() {
                let (before, group) = rest.split_at(rest.len().saturating_sub(GROUP));
                expected.extend(group.iter().map(|_| (Event::Write(0), free)));
                expected.extend(group.iter().map(|&page| (Event::Flush(page), free)));
                free += group.len();
                rest = before;
            }
            assert_eq!(range.take_events(), expected, "{count} pages");
            assert_eq!(memory.allocator.counts().free, count);
            assert_eq!(range.free_addresses(), PAGES);
            for address in addresses {
                assert_eq!(range.find(address), None);
            }
        }
    }

    #[test]
    fn no_old_translation_is_left_when_an_address_is_used_again() {
        let memory = memory_with(6);
        let range = open_range(&memory);
        let old = range.allocate(3, Guards::None).unwrap();
        let address = old.address();
        for page in addresses(&old) {
            range.fill(page, 0xaa);
        }
        let old_frame = range.find(address).unwrap().physical;
        drop(old);

        // This takes the old frame, so the new page gets another one.
        let mut held = memory.allocator.allocate(1, 1).unwrap();
        assert_eq!(held.physical_address(), old_frame);
        held.bytes_mut().fill(0xbb);
        let new = range.allocate(1, Guards::None).unwrap();
        assert_eq!(new.address(), address);
        assert!(range.holds(address, 0));
        range.fill(address, 0xcc);
        assert!(filled(held.bytes(), 0xbb));
    }

    #[test]
    fn page_tables_stay_and_are_used_again() {
        let memory = memory_with(10);
        let range = open_range(&memory);
        // Pages 510 to 513 are in two page tables.
        range.skip(510);
        let new_tables = || {
            let region = range.allocate(4, Guards::None).unwrap();
            assert!(addresses(&region).iter().all(|&page| range.holds(page, 0)));
            drop(region);
            let events = range.take_events();
            events.iter().filter(|event| event.0.is_new_table()).count()
        };
        assert_eq!(new_tables(), 3, "one at level 2, two at level 1");
        assert_eq!(memory.allocator.counts().free, 7);
        assert_eq!(new_tables(), 0);
        assert_eq!(memory.allocator.counts().free, 7);
    }

    #[test]
    fn every_failure_is_undone() {
        for (count, tables) in [(1, 2), (4, 3)] {
            let needed = count + tables;
            for free in 0..=needed {
                let memory = memory_with(free);
                let range = open_range(&memory);
                range.skip(510);
                let result = range.allocate(count, Guards::None);
                if free == needed {
                    assert_eq!(result.unwrap().count(), count);
                    continue;
                }
                assert_eq!(result.map(|_| ()), Err(Error::OutOfFrames));
                assert_eq!(range.free_addresses(), PAGES - 510);
                for page in 510..510 + count as u64 {
                    let address = KERNEL_PAGES.start + page * PAGE_SIZE;
                    assert_eq!(range.find(address), None);
                }
                // Only the new page tables stay.
                let events = range.take_events();
                let new_tables = events.iter().filter(|event| event.0.is_new_table());
                assert_eq!(memory.allocator.counts().free, free - new_tables.count());
            }
        }
    }

    #[test]
    fn a_request_larger_than_the_free_memory_changes_no_page_table() {
        let memory = memory_with(5);
        let range = open_range(&memory);
        let result = range.allocate(6, Guards::Around).map(|_| ());
        assert_eq!(result, Err(Error::OutOfFrames));
        assert!(range.take_events().is_empty());
        assert_eq!(range.free_addresses(), PAGES);
    }

    #[test]
    fn running_out_of_addresses_is_an_error() {
        let memory = memory_with(8);
        let range = open_range(&memory);
        let result = |count, guards| range.allocate(count, guards).map(|_| ());
        let refused = Err(Error::OutOfAddresses);
        assert_eq!(result(PAGES + 1, Guards::None), refused);
        assert_eq!(result(PAGES - 1, Guards::Around), refused);
        for guards in [Guards::None, Guards::Around] {
            assert_eq!(result(usize::MAX, guards), refused);
        }
        // There are addresses for these, but not enough memory.
        assert_eq!(result(PAGES, Guards::None), Err(Error::OutOfFrames));
        assert_eq!(result(PAGES - 2, Guards::Around), Err(Error::OutOfFrames));
        assert_eq!(range.free_addresses(), PAGES);

        range.skip(PAGES - 3);
        let region = range.allocate(1, Guards::Around).unwrap();
        assert_eq!(result(1, Guards::None), refused);
        drop(region);
        assert_eq!(result(1, Guards::None), Ok(()));
    }

    #[test]
    fn guard_pages_are_reserved_and_never_mapped() {
        let memory = memory_with(8);
        let range = open_range(&memory);
        let page = |number: u64| KERNEL_PAGES.start + number * PAGE_SIZE;
        let regions = [
            (2, Guards::Around, 1),
            (1, Guards::Around, 5),
            (1, Guards::None, 7),
            (1, Guards::None, 8),
        ]
        .map(|(count, guards, first)| {
            let region = range.allocate(count, guards).unwrap();
            assert_eq!(region.address(), page(first));
            region
        });
        let mapped: Vec<u64> = (0..12)
            .filter(|&number| range.find(page(number)).is_some())
            .collect();
        assert_eq!(mapped, [1, 2, 5, 7, 8]);
        assert_eq!(range.free_addresses(), PAGES - 9);
        drop(regions);
        assert_eq!(range.free_addresses(), PAGES);
    }

    #[test]
    fn device_pages_are_uncached_and_have_guard_pages() {
        const REGISTERS: u64 = 0xfee0_0000;
        let memory = memory_with(3);
        let range = open_range(&memory);
        let before = range.allocate(1, Guards::None).unwrap();
        // SAFETY: Nothing accesses the page. This address is not in the memory
        // of the test.
        let address = unsafe { range.map_device(REGISTERS) }.unwrap();
        assert_eq!(address, before.address() + 2 * PAGE_SIZE);
        let expected = MappedPage {
            address,
            physical: REGISTERS,
            size: PAGE_SIZE,
            writable: true,
            executable: false,
            user: false,
            pat_entry: Cache::Uncached as u8,
        };
        assert_eq!(range.find(address), Some(expected));
        assert_eq!(range.find(address - PAGE_SIZE), None);
        assert_eq!(range.find(address + PAGE_SIZE), None);
        assert_eq!(range.free_addresses(), PAGES - 4);
        assert_eq!(memory.allocator.counts().free, 0, "one page and two tables");
    }

    #[test]
    fn a_device_page_that_cannot_be_mapped_changes_nothing() {
        let memory = memory_with(0);
        let range = open_range(&memory);
        let map = || {
            // SAFETY: Nothing accesses the page.
            unsafe { range.map_device(0xfee0_0000) }
        };
        assert_eq!(map(), Err(Error::OutOfFrames));
        assert_eq!(range.free_addresses(), PAGES);
        range.skip(PAGES - 2);
        assert_eq!(map(), Err(Error::OutOfAddresses));
        assert!(range.take_events().is_empty());
    }

    #[test]
    fn a_region_survives_the_way_through_its_address() {
        let memory = memory_with(8);
        let range = open_range(&memory);
        for guards in [Guards::None, Guards::Around] {
            let address = range.allocate(3, guards).unwrap().into_raw();
            range.fill(address, 7);
            assert!(range.free_addresses() < PAGES);
            // SAFETY: The address is from the call above, with the same count
            // and guard pages, and is given back once.
            let region = unsafe { Region::from_raw(&range, address, 3, guards) };
            assert_eq!((region.address(), region.count()), (address, 3));
            assert!(range.holds(address, 7));
            drop(region);
            assert_eq!(range.find(address), None);
            assert_eq!(range.free_addresses(), PAGES);
            assert_eq!(memory.allocator.counts().free, 6);
        }
    }

    #[test]
    fn an_address_outside_the_range_is_refused() {
        let start = KERNEL_PAGES.start;
        let end = start + PAGES as u64 * PAGE_SIZE;
        for address in [0, start - PAGE_SIZE, start + 1, end] {
            let result = std::panic::catch_unwind(|| {
                let memory = memory_with(0);
                let range = open_range(&memory);
                // SAFETY: The call panics before it makes a region.
                mem::forget(unsafe { Region::from_raw(&range, address, 1, Guards::None) });
            });
            assert!(result.is_err(), "{address:#x}");
        }
    }

    #[test]
    #[should_panic(expected = "is not mapped")]
    fn giving_a_page_back_twice_panics() {
        let memory = memory_with(4);
        let range = open_range(&memory);
        let address = range.allocate(1, Guards::None).unwrap().into_raw();
        for _ in 0..2 {
            // SAFETY: The second round breaks the rule on purpose. Nothing uses
            // the memory, and the call panics before it frees anything.
            drop(unsafe { Region::from_raw(&range, address, 1, Guards::None) });
        }
    }

    #[test]
    #[should_panic(expected = "is mapped already")]
    fn a_page_that_is_mapped_is_not_mapped_again() {
        let memory = memory_with(4);
        let range = open_range(&memory);
        range.allocate(1, Guards::None).unwrap().into_raw();
        // A mistake in the bookkeeping: the first address looks free.
        range.release(0, 1, Guards::None);
        let _ = range.allocate(1, Guards::None);
    }

    #[test]
    #[should_panic(expected = "the range has a level 3 table")]
    fn an_entry_of_the_top_level_table_is_never_added() {
        let memory = memory_with(4);
        let range = open_range(&memory);
        range.machine.with_tables(|tables, root| {
            // SAFETY: `root` is the top-level table of the test, and no page is
            // mapped.
            unsafe { tables.write(root, table_index(KERNEL_PAGES.start, 4), 0) };
        });
        let _ = range.allocate(1, Guards::None);
    }

    #[test]
    #[should_panic(expected = "at least one page")]
    fn a_request_for_no_pages_panics() {
        let memory = memory_with(0);
        let _ = open_range(&memory).allocate(0, Guards::Around);
    }

    #[test]
    fn threads_never_share_a_page() {
        const ROUNDS: usize = if cfg!(miri) { 20 } else { 2_000 };
        // 12 pages, and one table at level 2 and one at level 1.
        let memory = memory_with(12 + 2);
        let range = open_range(&memory);
        std::thread::scope(|scope| {
            for value in 1..=4 {
                let range = &range;
                scope.spawn(move || {
                    for round in 0..ROUNDS {
                        let guards = [Guards::None, Guards::Around][round % 2];
                        let region = range.allocate(1 + round % 3, guards).unwrap();
                        let pages = addresses(&region);
                        assert!(pages.iter().all(|&page| range.holds(page, 0)));
                        pages.iter().for_each(|&page| range.fill(page, value));
                        assert!(pages.iter().all(|&page| range.holds(page, value)));
                    }
                });
            }
        });
        assert_eq!(range.free_addresses(), PAGES);
        assert_eq!(memory.allocator.counts().free, 12);
        assert!(range.machine.tables.lock().tlb.is_empty());
    }
}
