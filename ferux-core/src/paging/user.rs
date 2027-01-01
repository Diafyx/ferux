//! The memory of a program: the page tables for the lower half of the address
//! space, and every frame that they lead to.
//!
//! The code works on every set of tables that implements [`EditTables`], like
//! the code for kernel memory in `range`. The kernel uses it through
//! `user_space`. There are two differences to kernel memory:
//!
//! - The addresses come from the file of the program or from the program itself.
//!   So a wrong address or a wrong number of pages is an error, never a panic.
//! - Page tables are freed too. A table is freed as soon as its last entry is
//!   empty, so an address space has only the tables that it needs.
//!
//! Every page and every table is open to user mode. Entries for the kernel come
//! from other functions, which cannot set the bit for that (see `entry`).
//!
//! # The upper half
//!
//! When a program causes an interrupt, the CPU stays on the page tables of the
//! program. So the kernel must be in them too, at the same addresses. A
//! top-level table from [`UserTables::with_kernel`] has copies of the upper 256
//! entries of the kernel's top-level table. They lead to the *same* tables at
//! level 3, so every later change of kernel memory below them is visible in all
//! address spaces. This works because the entries themselves never change after
//! boot (see `fixed_table` in `DirectMapTables`).
//!
//! The tables of the kernel do not belong to a [`UserTables`]. It never writes
//! to them and never frees them.
//!
//! # The TLB
//!
//! Nothing here flushes the TLB, because the CPU must not use the tables while
//! they change. A change needs exclusive access to the [`UserTables`], so the
//! compiler refuses it while something else borrows the value.
//!
//! # Copying
//!
//! An address that comes from a program is only a number here. It is never made
//! into a pointer or a reference. [`UserTables::read`] and [`UserTables::write`]
//! look up each page, check it, and copy through the kernel's own mapping of the
//! frame. So a wrong address is an error, and a page fault in the kernel is always
//! a mistake in the kernel.

use core::ops::Range;
use core::{iter, mem};

use super::entry::{ADDRESS, Access, MappedPage, USER, user_leaf, user_table_entry};
#[cfg(any(feature = "user-space-tests", test))]
use super::walk::visit;
use super::walk::{EditTables, find, shift, table_index};
use super::{ENTRIES, PAGE_SIZE};
use crate::frames::{FrameAllocator, OutOfFrames};

/// The addresses that a program can have memory at.
///
/// The first 64 KiB are left out, so that a null pointer faults, also with a
/// small offset. The last page of the lower half is left out, as in Linux: some
/// CPUs have errors that code at its very end can cause.
///
/// The upper half is the kernel's, so nothing here ever changes an entry for it.
pub(crate) const USER_PAGES: Range<u64> = 0x1_0000..0x7fff_ffff_f000;

/// Why pages of a program could not be mapped or unmapped. Nothing changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The request is for no pages.
    NoPages,
    /// The address is not at the start of a page.
    NotAligned,
    /// Some of the pages are not at addresses that a program can use.
    OutsideRange,
    /// One of the pages to map is mapped already.
    AlreadyMapped,
    /// One of the pages to unmap is not mapped.
    NotMapped,
    /// There are not enough free frames for the pages and their page tables.
    OutOfFrames,
}

/// Why data could not be copied from or to the memory of a program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyError {
    /// Some of the bytes are not at addresses that a program can use. Nothing was
    /// copied.
    OutsideRange,
    /// A page is not mapped.
    NotMapped,
    /// A page is mapped, but closed to user mode.
    ClosedToUser,
    /// A page is open to user mode, but the program must not write to it.
    NotWritable,
}

/// Copies between buffers of the kernel and frames, by their physical address.
pub(super) trait FrameMemory {
    /// Fills `to` with the bytes from `physical` on.
    ///
    /// # Safety
    ///
    /// All bytes must be in one frame that `self` covers. Nothing may write to
    /// them at the same time.
    unsafe fn copy_from_frame(&self, physical: u64, to: &mut [u8]);

    /// Writes `from` to the bytes from `physical` on.
    ///
    /// # Safety
    ///
    /// All bytes must be in one frame that `self` covers. Nothing else may use
    /// them at the same time, and no Rust reference to them may exist.
    unsafe fn copy_to_frame(&mut self, physical: u64, from: &[u8]);
}

impl From<OutOfFrames> for Error {
    fn from(_: OutOfFrames) -> Self {
        Self::OutOfFrames
    }
}

/// The page tables for the memory of one program, and that memory.
///
/// The tables are the only list of the frames. Dropping the value gives all of
/// them back to the frame allocator: the pages, then the tables.
///
/// Between two calls, this is always true:
///
/// - Every entry for the lower half that is not empty is from [`user_leaf`] or
///   [`user_table_entry`], and leads to a frame of `frames` that has no other
///   owner and no other entry.
/// - Every table except the top-level one has an entry that is not empty.
/// - The entries for the upper half are empty, or those of the kernel.
pub(super) struct UserTables<'a, T: EditTables> {
    tables: T,
    /// Where the frames for pages and page tables come from, and go back to.
    frames: &'a FrameAllocator,
    /// The physical address of the top-level table.
    root: u64,
}

impl<'a, T: EditTables> UserTables<'a, T> {
    /// Creates an address space that maps nothing. It needs one frame, for the
    /// top-level table.
    ///
    /// # Safety
    ///
    /// `tables` must read and write the frames of `frames`, by their physical
    /// address. The CPU must not use the tables while they change or after the
    /// value is dropped, and must not keep old translations from them.
    pub(super) unsafe fn new(tables: T, frames: &'a FrameAllocator) -> Result<Self, OutOfFrames> {
        let frame = frames.allocate(1, 1)?;
        let root = frame.physical_address();
        // From now on, `root` is the only record of the frame.
        mem::forget(frame);
        Ok(Self {
            tables,
            frames,
            root,
        })
    }

    /// Creates an address space that maps only the kernel, in the upper half.
    /// `kernel_root` is the physical address of the kernel's top-level table.
    ///
    /// # Panics
    ///
    /// If one of the entries for the kernel is open to user mode.
    ///
    /// # Safety
    ///
    /// As for [`new`](Self::new). `tables` must also read the table at
    /// `kernel_root`. Its entries for the upper half must not change, and the
    /// tables that they lead to must stay, as long as the value exists.
    pub(super) unsafe fn with_kernel(
        tables: T,
        frames: &'a FrameAllocator,
        kernel_root: u64,
    ) -> Result<Self, OutOfFrames> {
        // SAFETY: The caller guarantees the same conditions.
        let mut space = unsafe { Self::new(tables, frames)? };
        for index in ENTRIES / 2..ENTRIES {
            // SAFETY: The caller guarantees that this is a page table. An index is
            // less than 512.
            let entry = unsafe { space.tables.read(kernel_root, index) };
            assert!(
                entry & USER == 0,
                "entry {index} of the kernel's page tables is open to user mode"
            );
            // SAFETY: The table is ours, and the CPU does not use it yet. The entry
            // maps the kernel at the same addresses as before, with the same
            // rights.
            unsafe { space.tables.write(space.root, index, entry) };
        }
        Ok(space)
    }

    /// The physical address of the top-level table.
    #[cfg(target_os = "none")]
    pub(super) fn root(&self) -> u64 {
        self.root
    }

    /// Calls `f` with every page that is mapped, also those of the kernel, from
    /// the lowest address up.
    #[cfg(any(feature = "user-space-tests", test))]
    pub(super) fn for_each_page(&self, f: &mut impl FnMut(MappedPage)) {
        visit(&self.tables, self.root, f);
    }

    /// Returns the page that `address` is in, or `None` if it is not mapped.
    pub(super) fn find(&self, address: u64) -> Option<MappedPage> {
        find(&self.tables, self.root, address)
    }

    /// Maps `count` pages from `address` on to new frames, filled with zeros.
    ///
    /// On an error, nothing changed: also the page tables that were added for
    /// the request are gone.
    pub(super) fn map(&mut self, address: u64, count: usize, access: Access) -> Result<(), Error> {
        let pages = page_range(address, count)?;
        // A request that cannot succeed must not take all free frames first.
        if count > self.frames.counts().free {
            return Err(Error::OutOfFrames);
        }
        if each_page(&pages).any(|page| self.find(page).is_some()) {
            return Err(Error::AlreadyMapped);
        }
        for page in each_page(&pages) {
            if let Err(error) = self.map_page(page, access) {
                // None of the pages was mapped before the request. So every
                // page that is mapped there now belongs to it, and so does every
                // table on the way that is empty without these pages.
                self.clear(pages);
                return Err(error.into());
            }
        }
        Ok(())
    }

    /// Unmaps `count` pages from `address` on, and frees their frames and the
    /// page tables that are empty after that.
    ///
    /// On an error, nothing changed.
    pub(super) fn unmap(&mut self, address: u64, count: usize) -> Result<(), Error> {
        let pages = page_range(address, count)?;
        if each_page(&pages).any(|page| self.find(page).is_none()) {
            return Err(Error::NotMapped);
        }
        self.clear(pages);
        Ok(())
    }

    /// Maps the page at `address`, which must not be mapped, and adds the page
    /// tables that it needs. If there is no frame for one of them, the page is
    /// not mapped, and the tables that were added are left without an entry.
    fn map_page(&mut self, address: u64, access: Access) -> Result<(), OutOfFrames> {
        let page = self.frames.allocate(1, 1)?;
        let mut table = self.root;
        for level in [4, 3, 2] {
            let index = table_index(address, level);
            // SAFETY: `table` is the top-level table, or the table that an entry
            // of the level above leads to. All of them are frames of `frames`,
            // which `tables` covers. An index is less than 512.
            let entry = unsafe { self.tables.read(table, index) };
            table = if entry == 0 {
                let frame = self.frames.allocate(1, 1)?;
                let new = frame.physical_address();
                // SAFETY: As for the read. The new table is a frame of its own
                // that holds only zeros, so it maps nothing.
                unsafe { self.tables.write(table, index, user_table_entry(new)) };
                // From now on, the entry is the only record of the frame.
                mem::forget(frame);
                new
            } else {
                entry & ADDRESS
            };
        }
        let entry = user_leaf(page.physical_address(), access);
        // SAFETY: As for the read. The entry maps a frame that only `page` owns,
        // and `page` is forgotten below. So no other code uses its memory.
        unsafe { self.tables.write(table, table_index(address, 1), entry) };
        mem::forget(page);
        Ok(())
    }

    /// Unmaps all pages in `pages` that are mapped, and frees their frames. Then
    /// it frees every table on the way to them that is empty, except the
    /// top-level one.
    fn clear(&mut self, pages: Range<u64>) {
        // SAFETY: `root` is the top-level table, at level 4. It covers every
        // address.
        unsafe { self.clear_table(self.root, 4, pages) };
    }

    /// The part of [`clear`](Self::clear) for one table and the tables below it.
    ///
    /// # Safety
    ///
    /// `table` must be a table of this address space at `level`, on the way to
    /// every address in `pages`.
    unsafe fn clear_table(&mut self, table: u64, level: u32, pages: Range<u64>) {
        let size = 1 << shift(level);
        let mut start = pages.start;
        while start < pages.end {
            // The part of `pages` that one entry covers.
            let end = pages.end.min((start / size + 1) * size);
            let index = table_index(start, level);
            // SAFETY: The caller guarantees that this is one of our tables. An
            // index is less than 512.
            let entry = unsafe { self.tables.read(table, index) };
            let target = entry & ADDRESS;
            if entry != 0 && level > 1 {
                // SAFETY: The entry covers `start..end`, and leads to a table at
                // the level below.
                unsafe { self.clear_table(target, level - 1, start..end) };
            }
            // SAFETY: At level 2 and above, `target` is a table, as above.
            if entry != 0 && (level == 1 || unsafe { self.is_empty(target) }) {
                // SAFETY: As for the read. An empty entry maps nothing.
                unsafe { self.tables.write(table, index, 0) };
                // SAFETY: The entry was the only record of the frame since its
                // owner was forgotten in `map_page`, and it is empty now, so the
                // frame is freed once. A table is freed only without entries. The
                // caller of `new` guarantees that the CPU does not use the tables
                // or old translations from them, and this module never gives out
                // access to the memory of a page.
                unsafe { self.frames.free(target) };
            }
            start = end;
        }
    }

    /// Whether every entry of a table is empty.
    ///
    /// # Safety
    ///
    /// `table` must be a table of this address space.
    unsafe fn is_empty(&self, table: u64) -> bool {
        // SAFETY: The caller guarantees that this is one of our tables, which
        // has 512 entries.
        (0..ENTRIES).all(|index| unsafe { self.tables.read(table, index) } == 0)
    }
}

impl<T: EditTables + FrameMemory> UserTables<'_, T> {
    /// Fills `buffer` with the memory of the program from `address` on.
    ///
    /// Every page must be open to user mode. On an error, `buffer` may hold a part
    /// of the data.
    pub(super) fn read(&self, address: u64, buffer: &mut [u8]) -> Result<(), CopyError> {
        for (start, part) in page_parts(address, buffer.len())? {
            let physical = self.physical_address(start, false)?;
            // SAFETY: The page is one of the program, so it is a frame of `frames`,
            // which `tables` covers, and the part ends in the same page. Only
            // `write` and the program change it, and both need exclusive access to
            // `self`.
            unsafe { self.tables.copy_from_frame(physical, &mut buffer[part]) };
        }
        Ok(())
    }

    /// Writes `data` to the memory of the program from `address` on.
    ///
    /// Every page must be open to user mode and writable. The pages are checked and
    /// written one after the other. So on an error, the data for all pages before
    /// the wrong one is written, and nothing from there on.
    pub(super) fn write(&mut self, address: u64, data: &[u8]) -> Result<(), CopyError> {
        for (start, part) in page_parts(address, data.len())? {
            let physical = self.physical_address(start, true)?;
            // SAFETY: As in `read`. `self` is borrowed exclusively, and this module
            // never gives out references to the memory of a program, so nothing else
            // uses it now.
            unsafe { self.tables.copy_to_frame(physical, &data[part]) };
        }
        Ok(())
    }

    /// As [`write`](Self::write), but the pages do not have to be writable. For test
    /// kernels, which put the code of a program into executable pages.
    #[cfg(all(feature = "user-space-tests", target_os = "none"))]
    pub(super) fn fill(&mut self, address: u64, data: &[u8]) -> Result<(), CopyError> {
        for (start, part) in page_parts(address, data.len())? {
            let physical = self.physical_address(start, false)?;
            // SAFETY: As in `write`.
            unsafe { self.tables.copy_to_frame(physical, &data[part]) };
        }
        Ok(())
    }

    /// Reads a 32-bit number, with the lowest byte first, as x86-64 stores it. It
    /// can be at any address, also across a page border.
    pub(super) fn read_u32(&self, address: u64) -> Result<u32, CopyError> {
        self.read_array(address).map(u32::from_le_bytes)
    }

    /// As [`read_u32`](Self::read_u32), for a 64-bit number.
    pub(super) fn read_u64(&self, address: u64) -> Result<u64, CopyError> {
        self.read_array(address).map(u64::from_le_bytes)
    }

    fn read_array<const N: usize>(&self, address: u64) -> Result<[u8; N], CopyError> {
        let mut bytes = [0; N];
        self.read(address, &mut bytes)?;
        Ok(bytes)
    }

    /// Returns where the byte at `address` is in physical memory, if the program may
    /// read it, or write it if `write` is set. [`find`](Self::find) returns what the
    /// entries at all four levels allow together, as the CPU does.
    fn physical_address(&self, address: u64, write: bool) -> Result<u64, CopyError> {
        let page = self.find(address).ok_or(CopyError::NotMapped)?;
        if !page.user {
            return Err(CopyError::ClosedToUser);
        }
        if write && !page.writable {
            return Err(CopyError::NotWritable);
        }
        Ok(page.translate(address))
    }
}

impl<T: EditTables> Drop for UserTables<'_, T> {
    fn drop(&mut self) {
        // Nothing is ever mapped outside this range.
        self.clear(USER_PAGES);
        // SAFETY: `new` forgot the owner of the frame, and this is the only place
        // that frees it. The table has at most the entries of the kernel now,
        // whose tables stay. The caller of `new` guarantees that the CPU does not
        // use the table any more.
        unsafe { self.frames.free(self.root) };
    }
}

/// Returns the addresses of `count` pages from `address` on, if a program can
/// have memory there.
fn page_range(address: u64, count: usize) -> Result<Range<u64>, Error> {
    if count == 0 {
        return Err(Error::NoPages);
    }
    if !address.is_multiple_of(PAGE_SIZE) {
        return Err(Error::NotAligned);
    }
    let end = (count as u64)
        .checked_mul(PAGE_SIZE)
        .and_then(|size| address.checked_add(size))
        .ok_or(Error::OutsideRange)?;
    if address < USER_PAGES.start || end > USER_PAGES.end {
        return Err(Error::OutsideRange);
    }
    Ok(address..end)
}

/// Splits `length` bytes from `address` on at the page borders. Returns the address
/// of each part, and which of the bytes are in it.
///
/// All bytes must be in the range for programs. No bytes are no parts, whatever the
/// address is: an empty slice in Rust has an address that nothing is mapped at.
fn page_parts(
    address: u64,
    length: usize,
) -> Result<impl Iterator<Item = (u64, Range<usize>)> + use<>, CopyError> {
    let end = address
        .checked_add(length as u64)
        .ok_or(CopyError::OutsideRange)?;
    if length > 0 && (address < USER_PAGES.start || end > USER_PAGES.end) {
        return Err(CopyError::OutsideRange);
    }
    let mut done = 0;
    Ok(iter::from_fn(move || {
        let start = address + done as u64;
        let left_in_page = (PAGE_SIZE - start % PAGE_SIZE) as usize;
        let part = done..length.min(done + left_in_page);
        done = part.end;
        (!part.is_empty()).then_some((start, part))
    }))
}

/// The address of each page in `pages`.
fn each_page(pages: &Range<u64>) -> impl Iterator<Item = u64> + use<> {
    pages.clone().step_by(PAGE_SIZE as usize)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::super::entry::{Cache, Size, WRITABLE, leaf, table_entry};
    use super::super::fixtures::FrameTables;
    use super::super::walk::{Tables, walk};
    use super::*;
    use crate::frames::fixtures::{TestMemory, filled};
    use Access::{Executable, ReadOnly, Writable};

    /// Page tables end at a multiple of 2 MiB, tables at level 2 at a multiple
    /// of 1 GiB, and those at level 3 at a multiple of 512 GiB.
    const MIB_2: u64 = 1 << 21;
    const GIB: u64 = 1 << 30;
    const GIB_512: u64 = 1 << 39;

    type TestSpace<'a> = UserTables<'a, FrameTables<'a>>;

    fn new_space(memory: &TestMemory) -> Result<TestSpace<'_>, OutOfFrames> {
        // SAFETY: `FrameTables` reaches all frames of the memory. No CPU uses the
        // tables.
        unsafe { UserTables::new(FrameTables { memory }, &memory.allocator) }
    }

    /// Memory with `free` frames, and an address space that took one more.
    fn memory_with(free: usize) -> TestMemory {
        TestMemory::with_free_frames(free + 1)
    }

    impl TestSpace<'_> {
        fn free(&self) -> usize {
            self.frames.counts().free
        }

        /// Every page that is mapped, in order.
        fn pages(&self) -> Vec<MappedPage> {
            let mut pages = Vec::new();
            self.for_each_page(&mut |page| pages.push(page));
            pages
        }

        /// The memory of the page at `address`.
        fn memory(&mut self, address: u64) -> &mut [u8] {
            let page = self.find(address).unwrap();
            // SAFETY: The page is a frame that only this address space owns. The
            // result borrows it exclusively, so there is no other access.
            unsafe { self.tables.frame(page.physical) }
        }
    }

    /// The addresses of the pages.
    fn addresses(pages: &[MappedPage]) -> Vec<u64> {
        pages.iter().map(|page| page.address).collect()
    }

    /// The number of tables below the top-level one that these pages need.
    fn tables_for<'a>(pages: impl Iterator<Item = &'a u64> + Clone) -> usize {
        let parts = |size| {
            pages
                .clone()
                .map(|page| page / size)
                .collect::<BTreeSet<_>>()
        };
        [MIB_2, GIB, GIB_512]
            .map(|size| parts(size).len())
            .iter()
            .sum()
    }

    #[test]
    fn pages_are_open_to_user_mode_and_have_the_access_that_was_asked_for() {
        let memory = memory_with(6);
        let mut space = new_space(&memory).unwrap();
        let first = USER_PAGES.start;
        let rights = [
            (ReadOnly, false, false),
            (Writable, true, false),
            (Executable, false, true),
        ];
        for (address, (access, ..)) in (first..).step_by(4096).zip(rights) {
            assert_eq!(space.map(address, 1, access), Ok(()));
        }
        let pages = space.pages();
        let expected = |address: u64, writable, executable| MappedPage {
            address,
            physical: space.find(address).unwrap().physical,
            size: PAGE_SIZE,
            writable,
            executable,
            // This is true only if the entries at all four levels allow it.
            user: true,
            pat_entry: Cache::WriteBack as u8,
        };
        let expected: Vec<MappedPage> = (first..)
            .step_by(4096)
            .zip(rights)
            .map(|(address, (_, writable, executable))| expected(address, writable, executable))
            .collect();
        assert_eq!(pages, expected);
    }

    #[test]
    fn every_page_has_its_own_frame_and_starts_with_zeros() {
        let memory = memory_with(2 * 7);
        let mut spaces = [(); 2].map(|()| {
            let mut space = new_space(&memory).unwrap();
            space.map(MIB_2, 3, Writable).unwrap();
            space
        });
        let all = [0, 1, 2].map(|page| MIB_2 + page * PAGE_SIZE);
        let mut value = 0;
        for space in &mut spaces {
            for address in all {
                assert!(filled(space.memory(address), 0));
                value += 1;
                space.memory(address).fill(value);
            }
        }
        // The same addresses lead to other memory in the second address space.
        let mut value = 0;
        for space in &mut spaces {
            for address in all {
                value += 1;
                assert!(filled(space.memory(address), value), "{address:#x}");
            }
        }
        // A page that is mapped again has nothing of what was there before.
        let [first, second] = &mut spaces;
        first.unmap(all[1], 1).unwrap();
        first.map(all[1], 1, ReadOnly).unwrap();
        assert!(filled(first.memory(all[1]), 0));
        assert!(filled(first.memory(all[0]), 1));
        assert!(filled(second.memory(all[1]), 5));
    }

    #[test]
    fn the_range_leaves_out_both_ends() {
        let lower_half = 1u64 << 47;
        assert_eq!(USER_PAGES, 64 * 1024..lower_half - PAGE_SIZE);
    }

    #[test]
    fn only_addresses_for_programs_can_be_mapped() {
        let memory = memory_with(8);
        let mut space = new_space(&memory).unwrap();
        let (start, end) = (USER_PAGES.start, USER_PAGES.end);
        let last = end - PAGE_SIZE;
        // Both numbers of pages are too large for a number of bytes: the first
        // one wraps around to one page.
        let too_many = [(1 << 52) + 1, usize::MAX];
        let refused = [
            (start, 0, Error::NoPages),
            (0, 0, Error::NoPages),
            (start + 1, 1, Error::NotAligned),
            (start + PAGE_SIZE - 1, 1, Error::NotAligned),
            (u64::MAX, 1, Error::NotAligned),
            (0, 1, Error::OutsideRange),
            (start - PAGE_SIZE, 1, Error::OutsideRange),
            (start - PAGE_SIZE, 2, Error::OutsideRange),
            (end, 1, Error::OutsideRange),
            (last, 2, Error::OutsideRange),
            (0xffff_8000_0000_0000, 1, Error::OutsideRange),
            (0xffff_ffff_8000_0000, 1, Error::OutsideRange),
            // The end is 2^64, and one page more is at 0.
            (0_u64.wrapping_sub(PAGE_SIZE), 1, Error::OutsideRange),
            (0_u64.wrapping_sub(PAGE_SIZE), 0x20, Error::OutsideRange),
            (start, too_many[0], Error::OutsideRange),
            (start, too_many[1], Error::OutsideRange),
        ];
        for (address, count, error) in refused {
            let context = format!("{address:#x} {count:#x}");
            assert_eq!(space.map(address, count, Writable), Err(error), "{context}");
            assert_eq!(space.unmap(address, count), Err(error), "{context}");
        }
        assert_eq!((space.pages(), space.free()), (vec![], 8));

        // The first and the last page of the range, which share no table.
        assert_eq!(space.map(start, 1, Writable), Ok(()));
        assert_eq!(space.map(last, 1, Writable), Ok(()));
        assert_eq!(addresses(&space.pages()), [start, last]);
        assert_eq!(space.free(), 0);
        assert_eq!(space.unmap(last, 1), Ok(()));
        assert_eq!(space.unmap(start, 1), Ok(()));
        assert_eq!((space.pages(), space.free()), (vec![], 8));
    }

    #[test]
    fn a_request_for_the_whole_range_takes_no_memory() {
        let memory = memory_with(8);
        let mut space = new_space(&memory).unwrap();
        let all = ((USER_PAGES.end - USER_PAGES.start) / PAGE_SIZE) as usize;
        for count in [9, all] {
            let result = space.map(USER_PAGES.start, count, Writable);
            assert_eq!(result, Err(Error::OutOfFrames));
            assert_eq!((space.pages(), space.free()), (vec![], 8));
        }
        assert_eq!(space.unmap(USER_PAGES.start, all), Err(Error::NotMapped));
    }

    #[test]
    fn a_page_that_is_mapped_already_is_an_error() {
        let memory = memory_with(20);
        let mut space = new_space(&memory).unwrap();
        let page = MIB_2;
        space.map(page, 1, ReadOnly).unwrap();
        space.memory(page).fill(7);
        let before = (space.pages(), space.free());
        // The page is the only one, the first, in the middle, and the last.
        for (pages_before, count) in [(0, 1), (0, 3), (1, 3), (2, 3)] {
            let result = space.map(page - pages_before * PAGE_SIZE, count, Writable);
            assert_eq!(result, Err(Error::AlreadyMapped));
            assert_eq!((space.pages(), space.free()), before);
        }
        assert!(filled(space.memory(page), 7));
    }

    #[test]
    fn a_page_that_is_not_mapped_is_an_error() {
        let memory = memory_with(20);
        let mut space = new_space(&memory).unwrap();
        // The page between the two is missing.
        let hole = MIB_2;
        space.map(hole - PAGE_SIZE, 1, Writable).unwrap();
        space.map(hole + PAGE_SIZE, 1, Writable).unwrap();
        let before = (space.pages(), space.free());
        // The hole is the only page, the last, in the middle, and the first.
        for (pages_before, count) in [(0, 1), (1, 2), (1, 3), (0, 2)] {
            let result = space.unmap(hole - pages_before * PAGE_SIZE, count);
            assert_eq!(result, Err(Error::NotMapped));
            assert_eq!((space.pages(), space.free()), before);
        }
    }

    /// Lets a request fail at each frame that it takes. The four pages are on
    /// both sides of the end of a table, at each level.
    #[test]
    fn running_out_of_frames_at_any_step_changes_nothing() {
        // Miri is slow, and the last border is the end of a table at every level.
        let borders = [MIB_2, GIB, GIB_512];
        for &border in &borders[if cfg!(miri) { 2 } else { 0 }..] {
            let start = border - 2 * PAGE_SIZE;
            let new: Vec<u64> = (0..4).map(|page| start + page * PAGE_SIZE).collect();
            // First in an empty address space, then with a page that needs some
            // of the same tables.
            for neighbor in [None, Some(border - 3 * PAGE_SIZE)] {
                let old: Vec<u64> = neighbor.into_iter().collect();
                let needed = 4 + tables_for(old.iter().chain(&new)) - tables_for(old.iter());
                let taken = old.len() + tables_for(old.iter());
                for free in 0..=needed {
                    let memory = memory_with(taken + free);
                    let mut space = new_space(&memory).unwrap();
                    for &page in &old {
                        space.map(page, 1, Writable).unwrap();
                        space.memory(page).fill(9);
                    }
                    let before = (space.pages(), space.free());
                    assert_eq!(before.1, free);
                    let result = space.map(start, 4, Executable);
                    if free == needed {
                        assert_eq!(result, Ok(()));
                        assert_eq!(space.free(), 0);
                        assert_eq!(
                            addresses(&space.pages()),
                            [old.clone(), new.clone()].concat()
                        );
                    } else {
                        assert_eq!(result, Err(Error::OutOfFrames));
                        assert_eq!((space.pages(), space.free()), before, "{free} free");
                    }
                    for &page in &old {
                        assert!(filled(space.memory(page), 9));
                    }
                    drop(space);
                    assert_eq!(memory.allocator.counts().free, taken + free + 1);
                }
            }
        }
    }

    #[test]
    fn a_page_table_is_freed_with_its_last_page() {
        let memory = memory_with(20);
        let mut space = new_space(&memory).unwrap();
        // Two pages in one page table, then one more page each that shares only
        // the tables from level 2, from level 3 and from level 4 on.
        let steps = [
            (MIB_2, 1 + 3),
            (MIB_2 + 511 * PAGE_SIZE, 1),
            (2 * MIB_2, 1 + 1),
            (GIB, 1 + 2),
            (GIB_512, 1 + 3),
        ];
        let mut free = 20;
        for (page, frames) in steps {
            space.map(page, 1, Writable).unwrap();
            free -= frames;
            assert_eq!(space.free(), free, "{page:#x}");
        }
        for (page, frames) in steps.into_iter().rev() {
            space.unmap(page, 1).unwrap();
            free += frames;
            assert_eq!(space.free(), free, "{page:#x}");
        }
        assert_eq!((space.pages(), space.free()), (vec![], 20));
    }

    #[test]
    fn dropping_an_address_space_gives_everything_back() {
        let memory = TestMemory::with_free_frames(24);
        let free = || memory.allocator.counts().free;
        let mut other = new_space(&memory).unwrap();
        other.map(MIB_2, 1, Writable).unwrap();
        other.memory(MIB_2).fill(3);
        assert_eq!(free(), 24 - 5);
        for round in 0..3 {
            let mut space = new_space(&memory).unwrap();
            space.map(USER_PAGES.start, 1 + round, Writable).unwrap();
            space.map(GIB_512 - PAGE_SIZE, 2, ReadOnly).unwrap();
            space
                .map(USER_PAGES.end - PAGE_SIZE, 1, Executable)
                .unwrap();
            assert!(free() < 24 - 5 - 4);
            drop(space);
            assert_eq!(free(), 24 - 5);
        }
        // The other address space still has its memory.
        assert!(filled(other.memory(MIB_2), 3));
        drop(other);
        assert_eq!(free(), 24);
    }

    /// The addresses of three top-level entries that the kernel has: its direct
    /// map, kernel memory, and the kernel image.
    const KERNEL: [u64; 3] = [
        0xffff_8000_0000_0000,
        0xffff_ff00_0000_0000,
        0xffff_ffff_8000_0000,
    ];

    /// Takes a frame that is never freed, and returns its physical address.
    fn kernel_frame(memory: &TestMemory) -> u64 {
        let frame = memory.allocator.allocate(1, 1).unwrap();
        let address = frame.physical_address();
        mem::forget(frame);
        address
    }

    /// Maps a page as the kernel does, with the page tables that it needs.
    fn map_for_the_kernel(memory: &TestMemory, root: u64, address: u64) {
        let mut tables = FrameTables { memory };
        let mut table = root;
        for level in [4, 3, 2] {
            let index = table_index(address, level);
            // SAFETY: These are page tables in frames of the memory. No CPU uses
            // them.
            unsafe {
                if tables.read(table, index) == 0 {
                    tables.write(table, index, table_entry(kernel_frame(memory)));
                }
                table = tables.read(table, index) & ADDRESS;
            }
        }
        let page = leaf(
            kernel_frame(memory),
            Writable,
            Cache::WriteBack,
            Size::Small,
        );
        // SAFETY: As above.
        unsafe { tables.write(table, table_index(address, 1), page) };
    }

    #[test]
    fn the_kernel_is_shared_and_closed_to_user_mode() {
        let memory = TestMemory::with_free_frames(40);
        let free = || memory.allocator.counts().free;
        let root = kernel_frame(&memory);
        // The page in the lower half must not be in the new address space.
        for page in [MIB_2].into_iter().chain(KERNEL) {
            map_for_the_kernel(&memory, root, page);
        }
        let kernel = FrameTables { memory: &memory };
        let top_level = || -> Vec<u64> {
            // SAFETY: `root` is a page table in a frame of the memory.
            let entry = |index| unsafe { kernel.read(root, index) };
            (0..ENTRIES).map(entry).collect()
        };
        let old_entries = top_level();
        let old_free = free();
        let new = || {
            let tables = FrameTables { memory: &memory };
            // SAFETY: `FrameTables` reaches all frames of the memory. No CPU uses
            // the tables, and the kernel's are never freed.
            unsafe { UserTables::with_kernel(tables, &memory.allocator, root) }.unwrap()
        };

        let mut space = new();
        assert_eq!(free(), old_free - 1);
        let pages = space.pages();
        assert_eq!(addresses(&pages), KERNEL);
        for page in pages {
            assert_eq!(find(&kernel, root, page.address), Some(page));
            assert!(!page.user);
        }

        space.map(MIB_2, 2, Writable).unwrap();
        space.map(USER_PAGES.end - PAGE_SIZE, 1, ReadOnly).unwrap();
        let open: Vec<bool> = space.pages().iter().map(|page| page.user).collect();
        assert_eq!(open, [true, true, true, false, false, false]);

        // The kernel maps one more page, with new tables at levels 2 and 1.
        let later = KERNEL[1] + GIB;
        map_for_the_kernel(&memory, root, later);
        assert!(space.find(later).is_some());
        assert_eq!(space.find(later), find(&kernel, root, later));

        // Dropping the address space leaves everything of the kernel.
        drop(space);
        assert_eq!(free(), old_free - 3);
        assert_eq!(top_level(), old_entries);
        assert_eq!(
            addresses(&new().pages()),
            [KERNEL[0], KERNEL[1], later, KERNEL[2]]
        );
    }

    #[test]
    #[should_panic = "entry 510 of the kernel's page tables is open to user mode"]
    fn a_kernel_entry_that_is_open_to_user_mode_is_refused() {
        let memory = TestMemory::with_free_frames(20);
        let root = kernel_frame(&memory);
        map_for_the_kernel(&memory, root, KERNEL[1]);
        let mut tables = FrameTables { memory: &memory };
        // SAFETY: These are page tables in frames of the memory. No CPU uses them,
        // and the kernel's are never freed.
        unsafe {
            let entry = tables.read(root, 510);
            tables.write(root, 510, entry | USER);
            let _ = UserTables::with_kernel(tables, &memory.allocator, root);
        }
    }

    #[test]
    fn an_address_space_needs_a_frame() {
        let memory = TestMemory::with_free_frames(1);
        let space = new_space(&memory).unwrap();
        assert_eq!(new_space(&memory).err(), Some(OutOfFrames));
        drop(space);
        assert!(new_space(&memory).is_ok());
    }

    /// Three pages in a row, whose frames are in the opposite order. The first one
    /// is `FIRST`.
    fn three_pages(memory: &TestMemory) -> TestSpace<'_> {
        let mut space = new_space(memory).unwrap();
        for page in [2, 1, 0] {
            space.map(FIRST + page * PAGE_SIZE, 1, Writable).unwrap();
        }
        space
    }

    const FIRST: u64 = MIB_2 - PAGE_SIZE;
    const PAGE: usize = PAGE_SIZE as usize;

    /// The bytes 1, 2, 3 and so on. The value 0 is left out, and 251 is prime, so
    /// the bytes of two pages differ.
    fn data(length: usize) -> Vec<u8> {
        (0..length).map(|index| (index % 251) as u8 + 1).collect()
    }

    #[test]
    fn data_is_copied_across_page_borders() {
        let places = [
            (0, 1),
            (0, PAGE),
            (0, 3 * PAGE),
            (5, 7),
            (PAGE - 1, 1),
            (PAGE - 1, 2),
            (PAGE - 1, PAGE + 2),
            (PAGE, PAGE + 1),
            (PAGE + 1, 2 * PAGE - 1),
            (3 * PAGE - 1, 1),
        ];
        let memory = memory_with(3 + 4);
        for (offset, length) in places {
            let mut space = three_pages(&memory);
            let data = data(length);
            assert_eq!(space.write(FIRST + offset as u64, &data), Ok(()));

            // The data is there, and all other bytes are still 0.
            let mut expected = vec![0; 3 * PAGE];
            expected[offset..offset + length].copy_from_slice(&data);
            for (page, expected) in (0..).zip(expected.chunks(PAGE)) {
                assert!(space.memory(FIRST + page * PAGE_SIZE) == expected);
            }
            // Reading gives the same data, and only as much as the buffer holds.
            let mut buffer = vec![0xee; length + 2];
            let inner = &mut buffer[1..=length];
            assert_eq!(space.read(FIRST + offset as u64, inner), Ok(()));
            assert!(buffer[1..=length] == data);
            assert_eq!([buffer[0], buffer[length + 1]], [0xee; 2]);
        }
    }

    #[test]
    fn only_addresses_for_programs_can_be_copied() {
        // The kernel has a page at the start of the upper half.
        let memory = TestMemory::with_free_frames(20);
        let root = kernel_frame(&memory);
        map_for_the_kernel(&memory, root, KERNEL[0]);
        let tables = FrameTables { memory: &memory };
        // SAFETY: `FrameTables` reaches all frames of the memory. No CPU uses the
        // tables, and the kernel's are never freed.
        let mut space =
            unsafe { UserTables::with_kernel(tables, &memory.allocator, root) }.unwrap();
        let (start, end) = (USER_PAGES.start, USER_PAGES.end);
        space.map(start, 1, Writable).unwrap();
        space.map(end - PAGE_SIZE, 1, Writable).unwrap();

        let refused = [
            (0, 1),
            (start - 1, 1),
            (start - 1, 2),
            (end - 1, 2),
            (end, 1),
            (1 << 47, 1),
            (KERNEL[0] - 1, 2),
            (KERNEL[0], 1),
            (KERNEL[0], PAGE),
            // The end is 2^64, and one byte more is at 0.
            (u64::MAX, 1),
            (u64::MAX, 2),
        ];
        for (address, length) in refused {
            let context = format!("{address:#x} {length}");
            let mut buffer = vec![0xee; length];
            let result = space.read(address, &mut buffer);
            assert_eq!(result, Err(CopyError::OutsideRange), "{context}");
            assert!(buffer == vec![0xee; length], "{context}");
            let result = space.write(address, &buffer);
            assert_eq!(result, Err(CopyError::OutsideRange), "{context}");
        }
        for address in [start, end - PAGE_SIZE, KERNEL[0]] {
            assert!(filled(space.memory(address), 0), "{address:#x}");
        }
        // No buffer is that long, but the check does not depend on it.
        for (address, length) in [(start, usize::MAX), (end, usize::MAX), (0, usize::MAX)] {
            let error = page_parts(address, length).err();
            assert_eq!(error, Some(CopyError::OutsideRange), "{address:#x}");
        }

        // The first and the last byte of the range.
        let mut byte = [0];
        for (address, value) in [(start, 3), (end - 1, 4)] {
            assert_eq!(space.write(address, &[value]), Ok(()));
            assert_eq!(space.read(address, &mut byte), Ok(()));
            assert_eq!(byte, [value]);
        }
        assert_eq!(space.memory(end - PAGE_SIZE)[PAGE - 1], 4);
    }

    #[test]
    fn copying_nothing_is_allowed_at_any_address() {
        let memory = memory_with(0);
        let mut space = new_space(&memory).unwrap();
        // An empty slice of bytes in Rust can have the address 1.
        for address in [0, 1, FIRST, USER_PAGES.end, KERNEL[0], u64::MAX] {
            assert_eq!(space.read(address, &mut []), Ok(()), "{address:#x}");
            assert_eq!(space.write(address, &[]), Ok(()), "{address:#x}");
        }
    }

    #[test]
    fn a_copy_stops_at_a_page_that_is_missing() {
        let memory = memory_with(3 + 4);
        let mut space = three_pages(&memory);
        space.unmap(FIRST + PAGE_SIZE, 1).unwrap();
        let data = data(2 * PAGE);
        // From the middle of the first page to the middle of the third one.
        let start = FIRST + PAGE_SIZE / 2;
        assert_eq!(space.write(start, &data), Err(CopyError::NotMapped));
        // The part in the first page is written, and nothing after the gap.
        let first = space.memory(FIRST);
        assert!(first[..PAGE / 2] == [0; PAGE / 2]);
        assert!(first[PAGE / 2..] == data[..PAGE / 2]);
        assert!(filled(space.memory(FIRST + 2 * PAGE_SIZE), 0));

        let mut buffer = vec![0xee; 2 * PAGE];
        assert_eq!(space.read(start, &mut buffer), Err(CopyError::NotMapped));
        let mut byte = [0xee];
        let missing = FIRST + PAGE_SIZE;
        assert_eq!(space.read(missing, &mut byte), Err(CopyError::NotMapped));
        assert_eq!(space.write(missing, &byte), Err(CopyError::NotMapped));
        assert_eq!(byte, [0xee]);
    }

    #[test]
    fn only_writable_pages_can_be_written() {
        for access in [ReadOnly, Executable] {
            let memory = memory_with(2 + 4);
            let mut space = new_space(&memory).unwrap();
            space.map(FIRST, 1, Writable).unwrap();
            space.map(FIRST + PAGE_SIZE, 1, access).unwrap();
            space.memory(FIRST + PAGE_SIZE).fill(7);
            let mut byte = [0];
            assert_eq!(space.read(FIRST + PAGE_SIZE, &mut byte), Ok(()));
            assert_eq!(byte, [7], "{access:?}");

            let result = space.write(FIRST + PAGE_SIZE, &[1]);
            assert_eq!(result, Err(CopyError::NotWritable), "{access:?}");
            // The part before the border is written.
            let result = space.write(FIRST + PAGE_SIZE - 2, &[1, 2, 3]);
            assert_eq!(result, Err(CopyError::NotWritable), "{access:?}");
            assert_eq!(space.memory(FIRST)[PAGE - 3..], [0, 1, 2]);
            assert!(filled(space.memory(FIRST + PAGE_SIZE), 7), "{access:?}");
        }
    }

    /// The entries at all four levels must allow a copy, as for the CPU.
    #[test]
    fn an_entry_at_any_level_can_forbid_a_copy() {
        for level in [4, 3, 2, 1] {
            let memory = memory_with(3 + 4);
            let mut space = three_pages(&memory);
            let table = walk(&space.tables, space.root, FIRST, level).unwrap();
            let index = table_index(FIRST, level);
            // SAFETY: This is an entry of a table in a frame of the memory. No CPU
            // uses it, and it leads to the same frame as before.
            let change = |space: &mut TestSpace<'_>, bit| unsafe {
                let entry = space.tables.read(table, index);
                space.tables.write(table, index, entry ^ bit);
            };
            let mut byte = [0xee];

            change(&mut space, WRITABLE);
            let result = space.write(FIRST, &byte);
            assert_eq!(result, Err(CopyError::NotWritable), "level {level}");
            assert_eq!(space.read(FIRST, &mut byte), Ok(()), "level {level}");
            assert_eq!(byte, [0]);
            change(&mut space, WRITABLE);

            change(&mut space, USER);
            byte = [0xee];
            let closed = Err(CopyError::ClosedToUser);
            assert_eq!(space.read(FIRST, &mut byte), closed, "level {level}");
            assert_eq!(space.write(FIRST, &byte), closed, "level {level}");
            assert_eq!(byte, [0xee]);
            change(&mut space, USER);

            assert_eq!(space.write(FIRST, &byte), Ok(()));
            assert_eq!(space.memory(FIRST)[0], 0xee);
        }
    }

    #[test]
    fn numbers_have_their_lowest_byte_first() {
        let memory = memory_with(3 + 4);
        let mut space = three_pages(&memory);
        // Two bytes before the border, and the others after it.
        let address = FIRST + PAGE_SIZE - 2;
        space.write(address, &[1, 2, 3, 4, 5, 6, 7, 0x88]).unwrap();
        assert_eq!(space.read_u32(address), Ok(0x0403_0201));
        assert_eq!(space.read_u64(address), Ok(0x8807_0605_0403_0201));
        // The last numbers in the third page, then one byte further.
        let end = FIRST + 3 * PAGE_SIZE;
        assert_eq!(space.read_u32(end - 4), Ok(0));
        assert_eq!(space.read_u64(end - 8), Ok(0));
        assert_eq!(space.read_u32(end - 3), Err(CopyError::NotMapped));
        assert_eq!(space.read_u64(end - 7), Err(CopyError::NotMapped));
        assert_eq!(space.read_u64(KERNEL[0]), Err(CopyError::OutsideRange));
    }

    /// What the tables should map: the address of each page, and its access.
    type Model = BTreeMap<u64, Access>;

    /// What a request to map `count` pages should return.
    fn expected_map(model: &Model, free: usize, address: u64, count: usize) -> Result<(), Error> {
        let new: Vec<u64> = page_range(address, count)?.step_by(4096).collect();
        if new.iter().any(|page| model.contains_key(page)) && count <= free {
            return Err(Error::AlreadyMapped);
        }
        let all = model.keys().chain(&new);
        if count + tables_for(all) - tables_for(model.keys()) > free {
            return Err(Error::OutOfFrames);
        }
        Ok(())
    }

    /// Maps and unmaps pages in steps that look random but are the same in every
    /// run, and compares the tables with a simple list after each step.
    #[test]
    fn random_steps_match_a_simple_list() {
        const STEPS: usize = if cfg!(miri) { 25 } else { 5_000 };
        const FREE: usize = 30;
        // The limits of the range, and the ends of tables at each level.
        let places = [USER_PAGES.start, MIB_2, GIB, GIB_512, USER_PAGES.end];
        let mut seed = 1u64;
        // A linear congruential generator, with the constants of MMIX.
        let mut random = |limit: u64| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % limit
        };
        let memory = memory_with(FREE);
        let mut space = new_space(&memory).unwrap();
        let mut model = Model::new();
        let mut results = BTreeMap::new();
        for step in 0..STEPS {
            let mut address = places[random(5) as usize] + random(8) * PAGE_SIZE - 4 * PAGE_SIZE;
            if random(20) == 0 {
                address += 1 + random(PAGE_SIZE - 1);
            }
            let count = random(6) as usize;
            let (expected, result);
            if random(2) == 0 {
                let access = [ReadOnly, Writable, Executable][random(3) as usize];
                expected = expected_map(&model, space.free(), address, count);
                result = space.map(address, count, access);
                if result.is_ok() {
                    model.extend(
                        each_page(&page_range(address, count).unwrap()).map(|page| (page, access)),
                    );
                }
            } else {
                expected = page_range(address, count).and_then(|pages| {
                    let mapped = each_page(&pages).all(|page| model.contains_key(&page));
                    mapped.then_some(()).ok_or(Error::NotMapped)
                });
                result = space.unmap(address, count);
                if result.is_ok() {
                    model.retain(|page, _| !page_range(address, count).unwrap().contains(page));
                }
            }
            let context = format!("step {step}: {address:#x} {count}");
            assert_eq!(result, expected, "{context}");
            *results.entry(format!("{result:?}")).or_insert(0) += 1;

            let pages = space.pages();
            assert!(pages.iter().all(|page| page.user), "{context}");
            let found: Vec<_> = pages
                .iter()
                .map(|page| (page.address, page.writable, page.executable))
                .collect();
            let listed: Vec<_> = model
                .iter()
                .map(|(&page, &access)| (page, access == Writable, access == Executable))
                .collect();
            assert_eq!(found, listed, "{context}");
            let frames: BTreeSet<u64> = pages.iter().map(|page| page.physical).collect();
            assert_eq!(frames.len(), pages.len(), "{context}");
            // No frame is lost, and no table stays without an entry.
            let used = model.len() + tables_for(model.keys());
            assert_eq!(space.free(), FREE - used, "{context}");
        }
        // Success and each of the six errors happened. Under Miri, there are too few
        // steps for that.
        assert!(cfg!(miri) || results.len() == 7, "{results:?}");
        drop(space);
        assert_eq!(memory.allocator.counts().free, FREE + 1);
    }
}
