//! Small, checked edits of the page tables that Limine built.
//!
//! Limine starts Ferux with 4-level paging. The CPU translates a virtual
//! address through four levels of page tables, each a 4 KiB table of 512
//! entries: the top-level table (level 4) that CR3 points to, then levels 3
//! and 2, then the page table (level 1) whose entry maps one 4 KiB page. An
//! entry at level 3 or 2 can also map a large page (1 GiB or 2 MiB) itself.
//!
//! Ferux reaches the tables through Limine's higher-half direct map (HHDM),
//! and supports two edits until full memory management arrives:
//!
//! - [`map_device_page`] maps one page of device registers, uncached, in the
//!   2 MiB slot right after the kernel image. The page table for that slot
//!   is reserved inside the kernel image, so no memory allocator is needed.
//! - [`unmap_guard_page`] marks a [`GuardPage`] as not present, so any access
//!   to it causes a page fault.
//!
//! Each edit walks the tables first and checks every entry on the way. If a
//! check fails, it returns an [`Error`] and writes nothing.

use core::cell::UnsafeCell;
#[cfg(target_os = "none")]
use core::ptr;

use crate::boot::{MemoryKind, MemoryRegion};
#[cfg(target_os = "none")]
use crate::{boot, cpu, sync::SpinLock};

/// The size of a page.
pub const PAGE_SIZE: u64 = 4096;

/// The size of a large page at level 2, and of the slot for device pages.
const LARGE_PAGE_SIZE: u64 = 2 * 1024 * 1024;

/// The number of entries in a page table.
const ENTRIES: usize = 512;

/// Entry bit: the entry is used.
const PRESENT: u64 = 1 << 0;
/// Entry bit: writes are allowed.
const WRITABLE: u64 = 1 << 1;
/// Entry bit: write-through caching. With [`CACHE_DISABLE`], it selects PAT
/// entry 3 for a 4 KiB page.
const WRITE_THROUGH: u64 = 1 << 3;
/// Entry bit: caching disabled.
const CACHE_DISABLE: u64 = 1 << 4;
/// Entry bit at levels 3 and 2: the entry maps a large page.
const LARGE: u64 = 1 << 7;
/// Entry bit: instructions may not be fetched from the page.
const NO_EXECUTE: u64 = 1 << 63;
/// The bits of an entry that hold a physical address.
const ADDRESS: u64 = 0x000f_ffff_ffff_f000;

/// The memory type value for uncached (UC) in the PAT.
const PAT_UNCACHED: u64 = 0x00;

/// Why a page table edit was refused. Nothing was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// 5-level paging is on. Ferux only supports 4-level paging.
    FiveLevelPaging,
    /// Limine did not report the offset of its higher-half direct map.
    NoDirectMap,
    /// There is no memory map, so the address cannot be checked.
    NoMemoryMap,
    /// The address is not at the start of a page.
    NotAligned,
    /// The physical address is beyond what the CPU can address.
    AddressTooHigh,
    /// The memory map lists the page as memory, not as device registers.
    NotDeviceMemory,
    /// PAT entry 3 does not mean uncached, so the mapping would be cached.
    PatNotUncached,
    /// Something is already mapped in the 2 MiB slot after the kernel image.
    SlotInUse,
    /// All 512 device pages in the slot are used.
    SlotFull,
    /// The address, or a table on the way to it, is not mapped.
    NotMapped,
    /// The address is mapped as part of a larger page.
    LargePage,
    /// The address is outside the kernel image.
    OutsideKernelImage,
}

/// Returns the index into the table at `level` (4 to 1) for `address`.
const fn table_index(address: u64, level: u32) -> usize {
    ((address >> (12 + 9 * (level - 1))) & 0x1ff) as usize
}

/// Returns `value` rounded up to a multiple of `align`, a power of two.
const fn align_up(value: u64, align: u64) -> u64 {
    (value + align - 1) & !(align - 1)
}

/// The level 2 entry that points to the page table at `table`.
const fn table_entry(table: u64) -> u64 {
    table | PRESENT | WRITABLE
}

/// The page table entry for one page of device registers at `physical`:
/// present, writable and uncached. With `no_execute`, instructions may not
/// run from it.
const fn device_entry(physical: u64, no_execute: bool) -> u64 {
    let entry = physical | PRESENT | WRITABLE | WRITE_THROUGH | CACHE_DISABLE;
    if no_execute {
        entry | NO_EXECUTE
    } else {
        entry
    }
}

/// Whether PAT entry 3, which [`device_entry`] selects, means uncached.
const fn pat_entry_3_is_uncached(pat: u64) -> bool {
    (pat >> 24) & 0x7 == PAT_UNCACHED
}

/// Checks that the memory map does not list the 4 KiB page at `physical` as
/// memory. Only regions of the reserved kind may overlap it, because the
/// direct map leaves those out, and Rust code never uses them. Pages that
/// the map does not list at all are allowed.
fn check_device_page(
    regions: impl Iterator<Item = MemoryRegion>,
    physical: u64,
) -> Result<(), Error> {
    let end = physical + PAGE_SIZE;
    for region in regions {
        let overlaps = region.base < end && physical < region.base.saturating_add(region.length);
        if overlaps && region.kind != MemoryKind::Reserved {
            return Err(Error::NotDeviceMemory);
        }
    }
    Ok(())
}

/// Reads and writes page table entries, by the physical address of their
/// table.
trait Tables {
    /// Returns entry `index` of the table at `table`.
    ///
    /// # Safety
    ///
    /// `table` must be the physical address of a page table in the active
    /// hierarchy, and `index` less than 512.
    unsafe fn read(&self, table: u64, index: usize) -> u64;

    /// Writes entry `index` of the table at `table`.
    ///
    /// # Safety
    ///
    /// As for [`Tables::read`]. The new entry must not map memory that Rust
    /// code uses in a way that breaks it.
    unsafe fn write(&mut self, table: u64, index: usize, entry: u64);
}

/// Follows the tables from the top-level table at `root` down to the table
/// at `level` on the way to `address`, and returns its physical address.
/// Every entry on the way must be present and must not map a large page.
///
/// `root` must be the top-level table of the hierarchy that `tables` reads.
fn walk(tables: &impl Tables, root: u64, address: u64, level: u32) -> Result<u64, Error> {
    let mut table = root;
    for current in (level + 1..=4).rev() {
        // SAFETY: `table` is `root`, or the address in a present entry that
        // maps no large page, which is the table one level down.
        let entry = unsafe { tables.read(table, table_index(address, current)) };
        if entry & PRESENT == 0 {
            return Err(Error::NotMapped);
        }
        if entry & LARGE != 0 {
            return Err(Error::LargePage);
        }
        table = entry & ADDRESS;
    }
    Ok(table)
}

/// Returns the physical address that `address` maps to, through a 4 KiB
/// page.
fn translate(tables: &impl Tables, root: u64, address: u64) -> Result<u64, Error> {
    let table = walk(tables, root, address, 1)?;
    // SAFETY: `walk` returned the page table on the way to `address`.
    let entry = unsafe { tables.read(table, table_index(address, 1)) };
    if entry & PRESENT == 0 {
        return Err(Error::NotMapped);
    }
    Ok((entry & ADDRESS) | (address & (PAGE_SIZE - 1)))
}

/// Installs the page table at `table` for the 2 MiB slot at `address`. The
/// level 2 entry for the slot must be empty, or nothing is written.
///
/// # Safety
///
/// `table` must be the physical address of a page table with only empty
/// entries, which nothing else uses as a page table.
unsafe fn install_table(
    tables: &mut impl Tables,
    root: u64,
    address: u64,
    table: u64,
) -> Result<(), Error> {
    let level_2 = walk(tables, root, address, 2)?;
    let index = table_index(address, 2);
    // SAFETY: `walk` returned the level 2 table on the way to `address`.
    if unsafe { tables.read(level_2, index) } != 0 {
        return Err(Error::SlotInUse);
    }
    // SAFETY: As above. The entry was empty, so nothing was mapped in the
    // slot. The caller guarantees that the new table is empty, so nothing is
    // mapped there after the write either.
    unsafe { tables.write(level_2, index, table_entry(table)) };
    Ok(())
}

/// Marks the 4 KiB page at `address` as not present. It must be mapped by a
/// page table entry, or nothing is written.
///
/// # Safety
///
/// No Rust code may read or write the page after this.
unsafe fn unmap(tables: &mut impl Tables, root: u64, address: u64) -> Result<(), Error> {
    let table = walk(tables, root, address, 1)?;
    let index = table_index(address, 1);
    // SAFETY: `walk` returned the page table on the way to `address`.
    let entry = unsafe { tables.read(table, index) };
    if entry & PRESENT == 0 {
        return Err(Error::NotMapped);
    }
    // SAFETY: As above. Clearing the present bit maps nothing new, and the
    // caller guarantees that no Rust code uses the page.
    unsafe { tables.write(table, index, entry & !PRESENT) };
    Ok(())
}

/// The active page tables, reached through the higher-half direct map.
#[cfg(target_os = "none")]
struct ActiveTables {
    /// The offset of the direct map.
    hhdm: u64,
}

#[cfg(target_os = "none")]
impl ActiveTables {
    /// Returns the active tables and the physical address of their top-level
    /// table.
    fn get() -> Result<(Self, u64), Error> {
        if cpu::five_level_paging() {
            return Err(Error::FiveLevelPaging);
        }
        let hhdm = boot::hhdm_offset().ok_or(Error::NoDirectMap)?;
        Ok((Self { hhdm }, cpu::page_table_root()))
    }

    /// The virtual address of entry `index` of the table at `table`.
    fn entry(&self, table: u64, index: usize) -> *mut u64 {
        (self.hhdm + table + 8 * index as u64) as *mut u64
    }
}

#[cfg(target_os = "none")]
impl Tables for ActiveTables {
    unsafe fn read(&self, table: u64, index: usize) -> u64 {
        // SAFETY: The caller guarantees that `table` is a page table of the
        // active hierarchy and that `index` is inside it. Limine's tables
        // are in bootloader-reclaimable memory, and the device page table is
        // in the kernel image. The direct map covers both, so the entry is
        // mapped and 8-byte aligned. The read is volatile, because the CPU
        // writes the accessed and dirty bits of entries.
        unsafe { ptr::read_volatile(self.entry(table, index)) }
    }

    unsafe fn write(&mut self, table: u64, index: usize, entry: u64) {
        // SAFETY: As for `read`. The direct map is writable. Every edit
        // holds the `EDITS` lock, so no other edit writes at the same time.
        // The caller guarantees that the new entry is sound.
        unsafe { ptr::write_volatile(self.entry(table, index), entry) };
    }
}

/// A page table, reserved in the kernel image for the device page slot.
#[cfg(target_os = "none")]
#[repr(C, align(4096))]
struct PageTable(UnsafeCell<[u64; ENTRIES]>);

// SAFETY: Rust code never creates a reference to the table. Only the CPU
// reads it, and `ActiveTables` writes it through the direct map while it
// holds the `EDITS` lock.
#[cfg(target_os = "none")]
unsafe impl Sync for PageTable {}

/// The page table for the device page slot. It starts empty.
#[cfg(target_os = "none")]
static DEVICE_TABLE: PageTable = PageTable(UnsafeCell::new([0; ENTRIES]));

/// The device page slot, once [`map_device_page`] has set it up.
#[cfg(target_os = "none")]
struct Slot {
    /// The virtual address of the slot.
    start: u64,
    /// The physical address of [`DEVICE_TABLE`].
    table: u64,
    /// The number of pages mapped so far.
    used: usize,
}

/// Held during every edit, so only one edit runs at a time.
#[cfg(target_os = "none")]
static EDITS: SpinLock<Option<Slot>> = SpinLock::new(None);

/// A mapped page of device registers. The mapping stays for the rest of the
/// run.
#[derive(Debug)]
pub struct DevicePage {
    address: u64,
}

impl DevicePage {
    /// The virtual address of the page.
    pub fn address(&self) -> u64 {
        self.address
    }

    /// Reads the 32-bit register at byte `offset` in the page.
    ///
    /// # Panics
    ///
    /// If `offset` is not a multiple of 4, or the register would not be
    /// inside the page.
    pub fn read_u32(&self, offset: usize) -> u32 {
        assert!(
            offset.is_multiple_of(4) && offset <= PAGE_SIZE as usize - 4,
            "register offset {offset:#x} is not an aligned offset inside the page"
        );
        // SAFETY: `map_device_page` mapped this page, readable and uncached,
        // and never unmaps it. The read is 4-byte aligned and inside the
        // page. The memory map does not list the page as memory, so no Rust
        // value lives there. The read is volatile, because the device sees
        // every access.
        unsafe {
            (self.address as *const u32)
                .byte_add(offset)
                .read_volatile()
        }
    }

    /// Writes `value` to the 32-bit register at byte `offset` in the page.
    ///
    /// # Panics
    ///
    /// As for [`DevicePage::read_u32`].
    ///
    /// # Safety
    ///
    /// The write must not make the device change memory that Rust code uses,
    /// for example by starting a transfer into it.
    pub unsafe fn write_u32(&self, offset: usize, value: u32) {
        assert!(
            offset.is_multiple_of(4) && offset <= PAGE_SIZE as usize - 4,
            "register offset {offset:#x} is not an aligned offset inside the page"
        );
        // SAFETY: As for `read_u32`, the page is mapped writable and the
        // write is aligned and inside it. The caller guarantees what the
        // device does with the value.
        unsafe {
            (self.address as *mut u32)
                .byte_add(offset)
                .write_volatile(value)
        }
    }
}

/// Maps the 4 KiB page of device registers at the physical address
/// `physical`, uncached, writable and not executable, and returns it.
///
/// The page goes in the 2 MiB slot right after the kernel image, which has
/// room for 512 pages. The first call installs the page table for the slot.
///
/// Refused, with nothing written, if:
///
/// - `physical` is not page-aligned, or beyond what the CPU can address;
/// - the memory map lists the page as anything but reserved, because then it
///   may be memory that Rust code uses, or that the direct map already maps
///   with a different caching type;
/// - PAT entry 3 does not mean uncached;
/// - 5-level paging is on, or there is no direct map or memory map;
/// - the slot is in use by another mapping, or full.
#[cfg(target_os = "none")]
pub fn map_device_page(physical: u64) -> Result<DevicePage, Error> {
    if !physical.is_multiple_of(PAGE_SIZE) {
        return Err(Error::NotAligned);
    }
    if physical >> cpu::physical_address_bits() != 0 {
        return Err(Error::AddressTooHigh);
    }
    let regions = boot::memory_map().map_err(|_| Error::NoMemoryMap)?;
    check_device_page(regions, physical)?;
    // Without a PAT, the two cache bits mean uncached by themselves.
    if cpu::page_attribute_table().is_some_and(|pat| !pat_entry_3_is_uncached(pat)) {
        return Err(Error::PatNotUncached);
    }
    let (mut tables, root) = ActiveTables::get()?;

    let mut slot = EDITS.lock();
    if slot.is_none() {
        let start = align_up(boot::kernel_image().end, LARGE_PAGE_SIZE);
        let table = translate(&tables, root, DEVICE_TABLE.0.get() as u64)?;
        // SAFETY: `table` is the physical address of `DEVICE_TABLE`. It
        // starts empty, and this is its only use, because `slot` is set
        // right after and the table is never installed again.
        unsafe { install_table(&mut tables, root, start, table)? };
        *slot = Some(Slot {
            start,
            table,
            used: 0,
        });
    }
    let Some(slot) = slot.as_mut() else {
        unreachable!("the slot was set up above");
    };
    if slot.used == ENTRIES {
        return Err(Error::SlotFull);
    }
    let address = slot.start + slot.used as u64 * PAGE_SIZE;
    let index = table_index(address, 1);
    // SAFETY: `slot.table` is the device page table, which `install_table`
    // put in the active hierarchy, and `index` is less than 512.
    if unsafe { tables.read(slot.table, index) } != 0 {
        return Err(Error::SlotInUse);
    }
    // SAFETY: As above. The entry was empty. The new entry maps a page that
    // the memory map lists as reserved or not at all, so it cannot point at
    // memory that Rust code uses. The direct map leaves such pages out, so
    // no other mapping gives the page a different caching type.
    unsafe {
        tables.write(
            slot.table,
            index,
            device_entry(physical, cpu::no_execute_enabled()),
        );
    }
    slot.used += 1;
    cpu::flush_page(address);
    Ok(DevicePage { address })
}

/// One page in the kernel image that no code reads or writes, so that
/// [`unmap_guard_page`] can unmap it. Any access to it after that causes a
/// page fault.
///
/// Declare it as a `static`. It is page-aligned and exactly one page large,
/// so nothing else shares its page.
///
/// ```
/// use ferux_core::paging::{GuardPage, PAGE_SIZE};
///
/// static GUARD: GuardPage = GuardPage::new();
/// assert_eq!(GUARD.address() % PAGE_SIZE, 0);
/// ```
///
/// The `UnsafeCell` makes it a variable. Without it, the compiler may give the
/// page the same address as a constant with the same bytes, which other code
/// may read. With it, a `'static` reference to a constant guard page, which
/// [`GuardPage::address`] and `unmap_guard_page` need, does not compile:
///
/// ```compile_fail
/// use ferux_core::paging::GuardPage;
///
/// const GUARD: &GuardPage = &GuardPage::new();
/// ```
///
/// ```compile_fail
/// use ferux_core::paging::GuardPage;
///
/// const GUARD: GuardPage = GuardPage::new();
/// let page: &'static GuardPage = &GUARD;
/// ```
#[repr(C, align(4096))]
pub struct GuardPage(UnsafeCell<[u8; PAGE_SIZE as usize]>);

// SAFETY: The contents are private, and no code reads or writes them. So
// sharing a guard page between threads is sound.
unsafe impl Sync for GuardPage {}

const _: () = assert!(size_of::<GuardPage>() == PAGE_SIZE as usize);

impl GuardPage {
    /// A guard page, for a `static`.
    #[expect(clippy::new_without_default, reason = "only for statics")]
    pub const fn new() -> Self {
        Self(UnsafeCell::new([0; PAGE_SIZE as usize]))
    }

    /// The virtual address of the page.
    pub fn address(&'static self) -> u64 {
        core::ptr::from_ref(self) as u64
    }
}

/// Marks a guard page as not present, and flushes it from the TLB.
///
/// Refused, with nothing written, if the page is not in the kernel image, is
/// already unmapped, is mapped as part of a larger page, or if 5-level
/// paging is on or Limine gave no direct map.
#[cfg(target_os = "none")]
pub fn unmap_guard_page(page: &'static GuardPage) -> Result<(), Error> {
    let address = page.address();
    if !boot::kernel_image().contains(&address) {
        return Err(Error::OutsideKernelImage);
    }
    let (mut tables, root) = ActiveTables::get()?;
    let _edits = EDITS.lock();
    // SAFETY: The contents of a `GuardPage` are private, and no code reads
    // or writes them. The page holds nothing else: a `GuardPage` is
    // page-aligned and one page large, and its `UnsafeCell` keeps the
    // compiler from placing it in the same memory as a constant.
    unsafe { unmap(&mut tables, root, address)? };
    cpu::flush_page(address);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    /// Page tables in a map from physical address to table. Records every
    /// write.
    #[derive(Clone, Default)]
    struct FakeTables {
        tables: HashMap<u64, [u64; ENTRIES]>,
        writes: Vec<(u64, usize, u64)>,
    }

    impl Tables for FakeTables {
        unsafe fn read(&self, table: u64, index: usize) -> u64 {
            self.tables[&table][index]
        }

        unsafe fn write(&mut self, table: u64, index: usize, entry: u64) {
            self.tables.get_mut(&table).unwrap()[index] = entry;
            self.writes.push((table, index, entry));
        }
    }

    const ROOT: u64 = 0x1000;
    const LEVEL_3: u64 = 0x2000;
    const LEVEL_2: u64 = 0x3000;
    const LEVEL_1: u64 = 0x4000;
    /// A kernel page at the start of the kernel's 2 MiB slot.
    const KERNEL: u64 = 0xffff_ffff_8000_0000;
    /// The next 2 MiB slot.
    const SLOT: u64 = KERNEL + LARGE_PAGE_SIZE;

    /// A hierarchy that maps `KERNEL` to physical 0x10_0000 with 4 KiB pages.
    fn hierarchy() -> FakeTables {
        let mut fake = FakeTables::default();
        let mut table = |address, index, entry| {
            let t = fake.tables.entry(address).or_insert([0; ENTRIES]);
            t[index] = entry;
        };
        table(ROOT, table_index(KERNEL, 4), LEVEL_3 | PRESENT | WRITABLE);
        table(
            LEVEL_3,
            table_index(KERNEL, 3),
            LEVEL_2 | PRESENT | WRITABLE,
        );
        table(
            LEVEL_2,
            table_index(KERNEL, 2),
            LEVEL_1 | PRESENT | WRITABLE,
        );
        table(
            LEVEL_1,
            table_index(KERNEL, 1),
            0x10_0000 | PRESENT | WRITABLE,
        );
        fake
    }

    #[test]
    fn indices_split_the_address() {
        let address = 0xffff_ffff_8020_3000;
        let indices: Vec<usize> = (1..=4).rev().map(|l| table_index(address, l)).collect();
        assert_eq!(indices, [511, 510, 1, 3]);
    }

    #[test]
    fn device_entries_are_uncached_and_not_executable() {
        assert_eq!(device_entry(0xfee0_0000, true), 0x8000_0000_fee0_001b);
        assert_eq!(device_entry(0xfee0_0000, false), 0xfee0_001b);
        assert_eq!(table_entry(0x4000), 0x4003);
    }

    #[test]
    fn pat_entry_3_must_be_uncached() {
        // Limine's layout: WB, WT, UC-, UC, WP, WC.
        assert!(pat_entry_3_is_uncached(0x0000_0105_0007_0406));
        // The power-on layout: WB, WT, UC-, UC, repeated.
        assert!(pat_entry_3_is_uncached(0x0007_0406_0007_0406));
        // Entry 3 set to write-back.
        assert!(!pat_entry_3_is_uncached(0x0000_0105_0607_0406));
    }

    #[test]
    fn device_pages_must_not_be_memory() {
        let region = |base, length, kind| MemoryRegion { base, length, kind };
        let map = [
            region(0, 0x9_f000, MemoryKind::Usable),
            region(0xf000_0000, 0x10_0000, MemoryKind::Reserved),
            region(0xfd00_0000, 0x40_0000, MemoryKind::Framebuffer),
        ];
        let check = |physical| check_device_page(map.iter().copied(), physical);
        assert_eq!(check(0xfee0_0000), Ok(()), "not listed");
        assert_eq!(check(0xf000_0000), Ok(()), "reserved");
        assert_eq!(check(0x9_e000), Err(Error::NotDeviceMemory), "usable");
        assert_eq!(check(0x9_f000), Ok(()), "right after usable");
        assert_eq!(check(0xfd3f_f000), Err(Error::NotDeviceMemory));
    }

    #[test]
    fn translate_follows_the_tables() {
        let fake = hierarchy();
        assert_eq!(translate(&fake, ROOT, KERNEL + 0x123), Ok(0x10_0123));
        assert_eq!(
            translate(&fake, ROOT, KERNEL + PAGE_SIZE),
            Err(Error::NotMapped)
        );
    }

    // The edits in these tests change only fake tables in a map. The CPU
    // never uses them, so the conditions of `install_table` and `unmap`
    // hold trivially.

    fn fake_install(fake: &mut FakeTables, address: u64, table: u64) -> Result<(), Error> {
        // SAFETY: Fake tables only, see above.
        unsafe { install_table(fake, ROOT, address, table) }
    }

    fn fake_unmap(fake: &mut FakeTables, address: u64) -> Result<(), Error> {
        // SAFETY: Fake tables only, see above.
        unsafe { unmap(fake, ROOT, address) }
    }

    #[test]
    fn install_table_fills_an_empty_slot_once() {
        let mut fake = hierarchy();
        assert_eq!(fake_install(&mut fake, SLOT, 0x5000), Ok(()));
        assert_eq!(fake.writes, [(LEVEL_2, 1, 0x5003)]);
        assert_eq!(fake_install(&mut fake, SLOT, 0x6000), Err(Error::SlotInUse));
        assert_eq!(fake.writes.len(), 1, "the refused install wrote nothing");
    }

    #[test]
    fn install_table_refuses_large_pages_and_missing_tables() {
        let mut fake = hierarchy();
        fake.tables.get_mut(&LEVEL_3).unwrap()[table_index(SLOT, 3)] |= LARGE;
        assert_eq!(fake_install(&mut fake, SLOT, 0x5000), Err(Error::LargePage));
        assert!(fake.writes.is_empty());
        let mut fake = hierarchy();
        // An address under a level 4 entry that is not present.
        assert_eq!(
            fake_install(&mut fake, 0xffff_8000_0000_0000, 0x5000),
            Err(Error::NotMapped)
        );
        assert!(fake.writes.is_empty());
    }

    #[test]
    fn unmap_clears_only_the_present_bit() {
        let mut fake = hierarchy();
        assert_eq!(fake_unmap(&mut fake, KERNEL), Ok(()));
        assert_eq!(fake.writes, [(LEVEL_1, 0, 0x10_0000 | WRITABLE)]);
        assert_eq!(fake_unmap(&mut fake, KERNEL), Err(Error::NotMapped));
        assert_eq!(fake.writes.len(), 1, "the refused unmap wrote nothing");
    }

    #[test]
    fn unmap_refuses_a_page_inside_a_large_page() {
        let mut fake = hierarchy();
        fake.tables.get_mut(&LEVEL_2).unwrap()[table_index(KERNEL, 2)] |= LARGE;
        assert_eq!(fake_unmap(&mut fake, KERNEL), Err(Error::LargePage));
        assert!(fake.writes.is_empty());
    }

    #[test]
    fn the_slot_starts_at_the_next_2_mib_boundary() {
        assert_eq!(align_up(KERNEL + 0x1_9000, LARGE_PAGE_SIZE), SLOT);
        assert_eq!(align_up(SLOT, LARGE_PAGE_SIZE), SLOT);
    }

    #[test]
    fn guard_pages_fill_exactly_one_page() {
        static GUARD: GuardPage = GuardPage::new();
        assert_eq!(GUARD.address() % PAGE_SIZE, 0);
        assert_eq!(size_of::<GuardPage>() as u64, PAGE_SIZE);
    }
}
