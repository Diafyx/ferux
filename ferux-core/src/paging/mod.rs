//! The page tables, which decide where each virtual address leads and what is
//! allowed there.
//!
//! Limine starts Ferux with 4-level paging. The CPU translates a virtual
//! address through four levels of page tables, each a 4 KiB table of 512
//! entries: the top-level table (level 4) that CR3 points to, then levels 3
//! and 2, then the page table (level 1) whose entry maps one 4 KiB page. An
//! entry at level 3 or 2 can also map a large page (1 GiB or 2 MiB) itself.
//!
//! [`init`] builds Ferux's own tables and switches to them. They map the
//! kernel image, the memory that Ferux uses, the framebuffer and the modules
//! that Limine loaded, and nothing else. No page is both writable and
//! executable. The new tables are built and checked before the switch, because
//! a mistake in them could reset the machine without a message:
//!
//! 1. `build` checks the finished tables against the plan they were built
//!    from.
//! 2. `compare` checks them again without the plan, against the tables that
//!    the CPU uses and the memory that the kernel uses at that moment.
//!
//! After the switch, one range of addresses is for pages that come and go while
//! the kernel runs:
//!
//! - [`pages::allocate`] maps memory for the kernel, and unmaps it again.
//! - [`map_device_page`] maps one page of device registers, uncached.
//!
//! [`unmap_guard_page`] marks a [`GuardPage`] in the kernel image as not
//! present, so any access to it causes a page fault. It works before and after
//! the switch.
//!
//! Each program will have page tables of its own, in a
//! [`user_space::UserSpace`]. They have the memory of the program in the lower
//! half of the address space, and the kernel in the upper half.
//!
//! Ferux reaches the tables through the higher-half direct map (HHDM), which
//! maps physical memory at a fixed offset.

mod build;
mod compare;
mod entry;
#[cfg(test)]
mod fixtures;
pub(crate) mod image;
#[cfg(target_os = "none")]
pub mod pages;
#[cfg(any(target_os = "none", test))]
mod range;
mod space;
#[cfg(any(target_os = "none", test))]
mod user;
#[cfg(target_os = "none")]
pub mod user_space;
mod walk;

#[cfg(target_os = "none")]
use core::arch::asm;
use core::cell::UnsafeCell;
use core::fmt;
use core::iter;
use core::ops::Range;
#[cfg(target_os = "none")]
use core::sync::atomic::{AtomicU64, Ordering};
#[cfg(target_os = "none")]
use core::{mem, ptr};

use crate::boot::{MemoryKind, MemoryRegion};
#[cfg(target_os = "none")]
use crate::frames::{self, Frames};
#[cfg(target_os = "none")]
use crate::sync::{SpinLock, SpinLockGuard};
#[cfg(target_os = "none")]
use crate::{boot, cpu, stack};
#[cfg(target_os = "none")]
use build::{BuildError, build};
#[cfg(target_os = "none")]
use compare::{Comparison, Use};
use entry::{Cache, PRESENT};
#[cfg(target_os = "none")]
use image::Image;
#[cfg(target_os = "none")]
use range::LiveTables;
#[cfg(target_os = "none")]
use space::AddressSpace;
#[cfg(target_os = "none")]
use user::FrameMemory;
use walk::{EditTables, table_index, walk};
#[cfg(target_os = "none")]
use walk::{Tables, find, visit};

pub use entry::MappedPage;
pub use image::ImageError;
#[cfg(any(target_os = "none", test))]
pub(crate) use user::USER_PAGES as USER_ADDRESSES;

/// The size of a page.
pub const PAGE_SIZE: u64 = 4096;

/// The size of a large page at level 2.
const LARGE_PAGE_SIZE: u64 = 2 * 1024 * 1024;

/// The number of entries in a page table.
const ENTRIES: usize = 512;

/// How many tables [`init`] makes room for at first. It takes twice as many
/// until they are enough. The number is so small on purpose: every boot tries
/// more than once, so the code for it is not used for the first time on a
/// machine with much memory.
#[cfg(target_os = "none")]
const FIRST_TABLE_COUNT: usize = 8;

/// Why the page tables could not be read, or an edit was refused. No page was
/// mapped or unmapped.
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
    /// The page is memory, not device registers.
    NotDeviceMemory,
    /// No-execute protection is off, so the mapping would be executable.
    NoExecuteOff,
    /// PAT entry 3 does not mean uncached, so the mapping would be cached.
    PatNotUncached,
    /// [`init`] has not switched to Ferux's own page tables yet.
    NotReady,
    /// There are not enough free frames for the page tables.
    OutOfFrames,
    /// There are not enough free addresses in a row.
    OutOfAddresses,
    /// The address, or a table on the way to it, is not mapped.
    NotMapped,
    /// The address is mapped as part of a larger page.
    LargePage,
    /// The address is outside the kernel image.
    OutsideKernelImage,
}

#[cfg(any(target_os = "none", test))]
impl From<range::Error> for Error {
    fn from(error: range::Error) -> Self {
        match error {
            range::Error::OutOfFrames => Self::OutOfFrames,
            range::Error::OutOfAddresses => Self::OutOfAddresses,
        }
    }
}

/// Why [`init`] did not switch to Ferux's own page tables. The old ones are
/// still active, and no memory is lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitError {
    /// [`init`] succeeded before.
    AlreadyInitialized,
    /// The IDT is not loaded yet. A mistake could not be reported.
    IdtNotLoaded,
    /// The code does not run on the kernel stack.
    NotOnKernelStack,
    /// The CPU has no no-execute protection.
    NoExecuteUnsupported,
    /// No-execute protection is off (EFER.NXE).
    NoExecuteOff,
    /// The kernel may write to read-only pages (CR0.WP is off).
    WriteProtectOff,
    /// 5-level paging is on. Ferux only supports 4-level paging.
    FiveLevelPaging,
    /// Global pages or process-context identifiers are on in this value of
    /// CR4, so the CPU could keep old translations.
    UnexpectedCr4(Hex),
    /// The CPU has no page attribute table (PAT), so there is no caching type
    /// for the framebuffer.
    NoPat,
    /// This value of the PAT does not have the types that Limine sets.
    UnexpectedPat(Hex),
    /// Limine did not report the offset of its higher-half direct map.
    NoDirectMap,
    /// There is no memory map. [`boot::memory_map`] says why.
    NoMemoryMap,
    /// Limine did not report where the kernel image is.
    NoExecutableAddress,
    /// Limine reports that the kernel image is at this virtual address, but it
    /// runs at another one.
    ImageMoved(Hex),
    /// The ELF headers of the kernel image cannot be used.
    BadImage(ImageError),
    /// Pages of the kernel image are not mapped now, but they are not the
    /// guard pages that Ferux unmapped.
    ImageNotMapped {
        /// How many pages are not mapped.
        pages: usize,
        /// How many guard pages Ferux unmapped.
        guard_pages: usize,
        /// The address of the first page that is not mapped, or 0.
        first: Hex,
    },
    /// The framebuffer at this virtual address is not in the direct map.
    UnexpectedFramebuffer(Hex),
    /// The memory at this physical address does not start and end at a page.
    UnalignedMemory(Hex),
    /// The memory at this physical address is beyond what the CPU can address.
    AddressTooHigh(Hex),
    /// The direct map is not in its part of the address space, or too long
    /// for it.
    DirectMapOutOfRange,
    /// Two ranges to map share the page at this virtual address.
    MappedTwice(Hex),
    /// There are not enough free frames in a row for the tables.
    OutOfFrames,
    /// The new tables are wrong at this virtual address.
    CheckFailed(Hex),
    /// The new tables map this many bytes that nothing asked for.
    UnexpectedPages(Hex),
}

/// A number that an error message shows in hexadecimal, such as an address.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Hex(pub u64);

impl fmt::Debug for Hex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#x}", self.0)
    }
}

/// The registers that decide what page table entries mean.
struct CpuState {
    cr0: u64,
    cr4: u64,
    /// The extended feature enable register.
    efer: u64,
    /// Whether the CPU has no-execute protection.
    has_no_execute: bool,
    /// The page attribute table, if the CPU has one.
    pat: Option<u64>,
}

impl CpuState {
    /// CR0.WP: read-only pages are read-only for the kernel too.
    const WRITE_PROTECT: u64 = 1 << 16;
    /// CR4.PGE: global pages stay in the TLB when CR3 changes.
    const GLOBAL_PAGES: u64 = 1 << 7;
    /// CR4.LA57: 5-level paging.
    const FIVE_LEVELS: u64 = 1 << 12;
    /// CR4.PCIDE: process-context identifiers. With them, translations can
    /// stay in the TLB when CR3 changes.
    const CONTEXT_IDS: u64 = 1 << 17;
    /// EFER.NXE: the no-execute bit in entries works. Without it, the bit is
    /// reserved, and every access through such an entry faults.
    const NO_EXECUTE_ENABLE: u64 = 1 << 11;

    /// Reads the registers.
    #[cfg(target_os = "none")]
    fn read() -> Self {
        Self {
            cr0: cpu::cr0(),
            cr4: cpu::cr4(),
            efer: cpu::efer(),
            has_no_execute: cpu::has_no_execute(),
            pat: cpu::page_attribute_table(),
        }
    }

    /// Checks that the CPU will read the new tables as they are meant. The
    /// Limine protocol guarantees every value on a CPU that has no-execute
    /// protection and a PAT, so Ferux changes none of them.
    fn check(&self) -> Result<(), InitError> {
        if !self.has_no_execute {
            return Err(InitError::NoExecuteUnsupported);
        }
        if self.efer & Self::NO_EXECUTE_ENABLE == 0 {
            return Err(InitError::NoExecuteOff);
        }
        if self.cr0 & Self::WRITE_PROTECT == 0 {
            return Err(InitError::WriteProtectOff);
        }
        if self.cr4 & Self::FIVE_LEVELS != 0 {
            return Err(InitError::FiveLevelPaging);
        }
        if self.cr4 & (Self::GLOBAL_PAGES | Self::CONTEXT_IDS) != 0 {
            return Err(InitError::UnexpectedCr4(Hex(self.cr4)));
        }
        let pat = self.pat.ok_or(InitError::NoPat)?;
        if !Cache::ALL.iter().all(|cache| cache.is_set_in(pat)) {
            return Err(InitError::UnexpectedPat(Hex(pat)));
        }
        Ok(())
    }
}

/// Checks that the image pages in `absent`, which the active tables do not
/// map, are the guard pages that Ferux unmapped.
///
/// The new tables leave out the same pages. If a mistake made mapped pages
/// look like absent ones, the kernel would be missing in the new tables.
fn check_absent_pages(
    absent: impl Iterator<Item = u64>,
    guard_pages: usize,
) -> Result<(), InitError> {
    let mut absent = absent.peekable();
    let first = Hex(absent.peek().copied().unwrap_or(0));
    let pages = absent.count();
    if pages != guard_pages {
        return Err(InitError::ImageNotMapped {
            pages,
            guard_pages,
            first,
        });
    }
    Ok(())
}

/// Returns the physical pages that hold `addresses`, a range in the direct map
/// at `direct_map`, or `None` if it is below the direct map.
fn physical_pages(addresses: &Range<u64>, direct_map: u64) -> Option<Range<u64>> {
    let start = addresses.start.checked_sub(direct_map)?;
    let end = addresses.end.checked_sub(direct_map)?;
    Some(start - start % PAGE_SIZE..end.checked_next_multiple_of(PAGE_SIZE)?)
}

/// What [`init`] built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Summary {
    /// The number of page tables, each one frame.
    pub tables: usize,
}

/// Builds Ferux's own page tables, checks them, and switches to them. After
/// that, [`pages::allocate`] can hand out kernel memory.
///
/// Every address that is mapped before and after leads to the same memory. So
/// references and pointers stay valid, but some memory becomes read-only or
/// not executable, and some is not mapped any more.
///
/// Call it once, at boot, after [`frames::init`] and [`cpu::idt::init`]. On an
/// error, nothing changed.
///
/// # Panics
///
/// If the CPU does not use the new tables after the switch.
#[cfg(target_os = "none")]
pub fn init() -> Result<Summary, InitError> {
    // Held until the switch is done, so no edit runs during it, and interrupts
    // are off.
    let edits = EDITS.lock();
    if own_root().is_some() {
        return Err(InitError::AlreadyInitialized);
    }
    if !cpu::idt::is_loaded() {
        return Err(InitError::IdtNotLoaded);
    }
    CpuState::read().check()?;
    if !stack::kernel_stack().contains(&cpu::stack_pointer()) {
        return Err(InitError::NotOnKernelStack);
    }

    let direct_map = boot::hhdm_offset().ok_or(InitError::NoDirectMap)?;
    let regions = boot::memory_map().map_err(|_| InitError::NoMemoryMap)?;
    let loaded = boot::executable_address().ok_or(InitError::NoExecutableAddress)?;
    let image_addresses = boot::kernel_image();
    if loaded.virtual_base != image_addresses.start {
        return Err(InitError::ImageMoved(Hex(loaded.virtual_base)));
    }
    let headers = boot::image_headers().map_err(InitError::BadImage)?;
    let image = Image::parse(headers, image_addresses.clone()).map_err(InitError::BadImage)?;
    let framebuffer = boot::framebuffer_range();
    let framebuffer_pages = match &framebuffer {
        Some(addresses) => Some(
            physical_pages(addresses, direct_map)
                .ok_or(InitError::UnexpectedFramebuffer(Hex(addresses.start)))?,
        ),
        None => None,
    };

    let old_root = cpu::page_table_root();
    let tables = DirectMapTables {
        direct_map,
        fixed_table: old_root,
    };
    let is_absent = |address: u64| find(&tables, old_root, address).is_none();
    let absent = image.pages().map(|(address, _)| address);
    check_absent_pages(absent.filter(|&page| is_absent(page)), edits.guard_pages)?;

    let stack_guards = stack::guard_pages().map(|(_, guard)| guard.address());
    let left_out = |address: u64| stack_guards.contains(&address) || is_absent(address);
    let space = AddressSpace {
        regions,
        direct_map,
        image: &image,
        image_start: image_addresses.start,
        image_physical: loaded.physical_base,
        framebuffer: framebuffer_pages,
        modules: boot::module_pages(),
        left_out: &left_out,
    };
    space.validate(cpu::physical_address_bits())?;
    let frames = build_in_frames(&space)?;
    compare_with_active(&tables, old_root, &frames, headers, framebuffer)
        .map_err(|address| InitError::CheckFailed(Hex(address)))?;

    let root = frames.physical_address();
    let summary = Summary {
        tables: frames.count(),
    };
    // From here on, the CPU owns the frames, for the rest of the run.
    mem::forget(frames);
    // SAFETY:
    // - `root` is the physical address of the first table in `frames`, which
    //   is the top-level table that `build` made. The borrow of the tables
    //   ended with `build_in_frames`, and nothing frees the frames.
    // - `build` checked every entry against the plan. `compare_with_active`
    //   checked without the plan that everything that is in use now is mapped
    //   at the same address, with the rights it needs: the whole image, which
    //   has this code, the statics, the stack, the GDT, the TSS and the IDT,
    //   all memory of the frame allocator and of the bootloader, the
    //   framebuffer and the modules. Only constants and modules became
    //   read-only, and nothing writes to a module.
    // - `CpuState::check` made sure that the CPU keeps no old translations.
    unsafe { cpu::load_page_tables(root) };
    assert_eq!(
        cpu::page_table_root(),
        root,
        "the CPU does not use the new page tables"
    );
    OWN_ROOT.store(root, Ordering::Release);
    // The next function takes a lock that is never held together with this one.
    drop(edits);
    pages::open();
    // No program has run yet, because its address space needs these tables.
    cpu::protection::init();
    Ok(summary)
}

/// Builds the tables for `space` in frames, and returns the frames. The first
/// one is the top-level table.
#[cfg(target_os = "none")]
fn build_in_frames(
    space: &AddressSpace<'_, impl Iterator<Item = MemoryRegion> + Clone>,
) -> Result<Frames<'static>, InitError> {
    let mut count = FIRST_TABLE_COUNT;
    loop {
        let mut frames =
            frames::allocate_contiguous(count, 1).map_err(|_| InitError::OutOfFrames)?;
        let start = frames.physical_address();
        match build(space, frames.tables_mut(), start) {
            Ok(used) => {
                frames.truncate(used);
                return Ok(frames);
            }
            // The frames are given back before the next try.
            Err(BuildError::OutOfTables) => count *= 2,
            Err(BuildError::Failed(error)) => return Err(error),
        }
    }
}

/// Checks that the new tables in `frames` keep everything usable that the
/// kernel uses now, on the active tables at `old_root`. The error is the first
/// address where they do not.
///
/// This does not use the plan of the new tables. Every address comes from the
/// CPU, the linker, the bootloader, or the code that uses it.
#[cfg(target_os = "none")]
fn compare_with_active(
    tables: &DirectMapTables,
    old_root: u64,
    frames: &Frames<'_>,
    headers: &[u8],
    framebuffer: Option<Range<u64>>,
) -> Result<(), u64> {
    let comparison = Comparison {
        old: tables,
        old_root,
        new: tables,
        new_root: frames.physical_address(),
        direct_map: tables.direct_map,
    };
    let memory = |addresses, usage| comparison.memory(addresses, usage, Cache::WriteBack);

    // The first instructions after the switch need these.
    let functions = [
        init as *const () as u64,
        cpu::load_page_tables as *const () as u64,
    ];
    for function in functions {
        memory(function..function + 1, Use::Execute)?;
    }
    memory(stack::kernel_stack(), Use::Write)?;
    // `ltr` writes to the GDT, and the CPU writes to the exception stacks.
    for table_or_stack in cpu::gdt::memory_in_use() {
        memory(table_or_stack, Use::Write)?;
    }
    memory(cpu::idt::memory_in_use(), Use::Read)?;
    let edits = &raw const EDITS as u64;
    memory(edits..edits + size_of_val(&EDITS) as u64, Use::Write)?;

    // All code, constants and variables, at both of their addresses.
    let stack_guards = stack::guard_pages().map(|(_, guard)| guard.address());
    comparison.image(boot::kernel_image(), headers, &stack_guards)?;

    // What the kernel reaches through the direct map: all memory that the
    // frame allocator hands out, and in it the new tables, and all memory that
    // the bootloader left.
    for region in boot::memory_map().into_iter().flatten() {
        if let MemoryKind::Usable | MemoryKind::BootloaderReclaimable = region.kind {
            let start = tables.direct_map + region.base;
            memory(start..start + region.length, Use::Write)?;
        }
    }
    let start = tables.direct_map + frames.physical_address();
    memory(start..start + frames.bytes().len() as u64, Use::Write)?;
    if let Some(addresses) = framebuffer {
        comparison.memory(addresses, Use::Write, Cache::WriteCombining)?;
    }
    // Safe code may hold references to the modules since the boot started.
    for module in boot::modules().into_iter().flatten() {
        let bytes = module.contents.as_ptr_range();
        memory(bytes.start as u64..bytes.end as u64, Use::Read)?;
    }
    Ok(())
}

/// Whether [`init`] has switched to Ferux's own page tables.
#[cfg(target_os = "none")]
pub(crate) fn own_tables_active() -> bool {
    own_root().is_some()
}

/// Returns the physical address of the top-level table that [`init`] built. `None`
/// before the CPU uses it. The table is never freed.
///
/// It takes no lock, because every thread switch needs it.
#[cfg(target_os = "none")]
pub(crate) fn own_root() -> Option<u64> {
    match OWN_ROOT.load(Ordering::Acquire) {
        0 => None,
        root => Some(root),
    }
}

/// Returns the page that `address` is in, or `None` if it is not mapped. The
/// answer is what the active page tables say now.
///
/// Refused if 5-level paging is on or Limine gave no direct map.
#[cfg(target_os = "none")]
pub fn lookup(address: u64) -> Result<Option<MappedPage>, Error> {
    let edits = EDITS.lock();
    let (tables, root) = DirectMapTables::active(&edits)?;
    Ok(find(&tables, root, address))
}

/// Calls `f` with every page that the active page tables map, from the lowest
/// address up.
///
/// The page tables are locked while `f` runs. If `f` calls a function of this
/// module that reads or changes them, or allocates or drops [`pages::Pages`],
/// the CPU core waits forever. The kernel heap does that for large requests, so
/// `f` must not use the heap. For example, it must not add to a `Vec`.
///
/// Refused if 5-level paging is on or Limine gave no direct map.
#[cfg(target_os = "none")]
pub fn for_each_page(mut f: impl FnMut(MappedPage)) -> Result<(), Error> {
    let edits = EDITS.lock();
    let (tables, root) = DirectMapTables::active(&edits)?;
    visit(&tables, root, &mut f);
    Ok(())
}

/// Checks that the memory map does not list the 4 KiB page at `physical` as
/// memory. Only regions of the reserved kind may overlap it, because the
/// direct map leaves those out, and Rust code never uses them. Pages that
/// the map does not list at all are allowed.
///
/// `image`, `framebuffer` and `modules` are the physical addresses of the
/// kernel image, of the framebuffer and of the modules. The page must not be in
/// them, also if the map does not list them. The Limine protocol calls its
/// entries for these illustrative.
fn check_device_page(
    regions: impl Iterator<Item = MemoryRegion>,
    image: &Range<u64>,
    framebuffer: Option<&Range<u64>>,
    modules: &[Range<u64>],
    physical: u64,
) -> Result<(), Error> {
    let end = physical + PAGE_SIZE;
    for used in iter::once(image).chain(framebuffer).chain(modules) {
        if used.start < end && physical < used.end {
            return Err(Error::NotDeviceMemory);
        }
    }
    for region in regions {
        let overlaps = region.base < end && physical < region.base.saturating_add(region.length);
        if overlaps && region.kind != MemoryKind::Reserved {
            return Err(Error::NotDeviceMemory);
        }
    }
    Ok(())
}

/// Returns the physical addresses of `addresses`, which must be mapped and in
/// one piece in physical memory too.
#[cfg(target_os = "none")]
fn physical_range(addresses: Range<u64>) -> Result<Range<u64>, Error> {
    let page = lookup(addresses.start)?.ok_or(Error::NotMapped)?;
    let start = page.translate(addresses.start);
    Ok(start..start + (addresses.end - addresses.start))
}

/// Marks the 4 KiB page at `address` as not present. It must be mapped by a
/// page table entry, or nothing is written.
///
/// # Safety
///
/// No Rust code may read or write the page after this. `root` must be the
/// top-level table of the hierarchy that `tables` reads and changes.
unsafe fn unmap(tables: &mut impl EditTables, root: u64, address: u64) -> Result<(), Error> {
    let table = walk(tables, root, address, 1)?;
    let index = table_index(address, 1);
    // SAFETY: `walk` returned the page table on the way to `address`, and
    // `table_index` returns less than 512.
    let entry = unsafe { tables.read(table, index) };
    if entry & PRESENT == 0 {
        return Err(Error::NotMapped);
    }
    // SAFETY: As above. Clearing the present bit maps nothing new, and the
    // caller guarantees that no Rust code uses the page.
    unsafe { tables.write(table, index, entry & !PRESENT) };
    Ok(())
}

/// Page tables in physical memory, reached through the direct map.
#[cfg(target_os = "none")]
struct DirectMapTables {
    /// The virtual address of physical address 0 in the direct map.
    direct_map: u64,
    /// The physical address of a top-level table that must not change, because
    /// its upper half is the kernel, in every address space.
    ///
    /// The address space of a program has copies of these entries (see `user`).
    /// If one of them changed after boot, the kernel would have different memory
    /// in different address spaces. So [`write`](EditTables::write) checks every
    /// edit. For the tables that the CPU uses, this is the table in CR3. For the
    /// tables of a program that the CPU does not use, it is the kernel's.
    fixed_table: u64,
}

#[cfg(target_os = "none")]
impl DirectMapTables {
    /// Returns access to the tables, and the physical address of the top-level
    /// table that the CPU uses. It needs the lock of `EDITS`, because [`init`]
    /// changes that table. The lock must be held until the last use of the
    /// tables.
    fn active(_edits: &SpinLockGuard<'_, Edits>) -> Result<(Self, u64), Error> {
        if cpu::five_level_paging() {
            return Err(Error::FiveLevelPaging);
        }
        let direct_map = boot::hhdm_offset().ok_or(Error::NoDirectMap)?;
        let root = cpu::page_table_root();
        let tables = Self {
            direct_map,
            fixed_table: root,
        };
        Ok((tables, root))
    }

    /// The virtual address of entry `index` of the table at `table`.
    fn entry(&self, table: u64, index: usize) -> *mut u64 {
        (self.direct_map + table + 8 * index as u64) as *mut u64
    }
}

#[cfg(target_os = "none")]
impl Tables for DirectMapTables {
    unsafe fn read(&self, table: u64, index: usize) -> u64 {
        // SAFETY: The caller guarantees that `table` is a page table and that
        // `index` is inside it. Limine's tables are in bootloader-reclaimable
        // memory. Ferux's own are in frames from the frame allocator, which are
        // in usable memory or, once Ferux reuses it, in bootloader-reclaimable
        // memory. The direct map covers both kinds, in Limine's tables and in
        // Ferux's, so the entry is mapped and 8-byte aligned. The read is
        // volatile, because the CPU writes the accessed and dirty bits of
        // entries.
        unsafe { ptr::read_volatile(self.entry(table, index)) }
    }
}

#[cfg(target_os = "none")]
impl EditTables for DirectMapTables {
    /// # Panics
    ///
    /// If the entry is in the top-level table that must not change.
    unsafe fn write(&mut self, table: u64, index: usize, entry: u64) {
        assert!(
            table != self.fixed_table,
            "entry {index} of the kernel's top-level page table must not change after boot"
        );
        // The write is an `asm!` block without the `nomem` option. So the
        // compiler finishes every memory access that comes before it in the
        // code, and starts none that comes after it. A page table entry changes
        // what an address means, which the compiler does not know:
        //
        // - A new frame or table must be filled with zeros before an entry
        //   leads to it. The zeros are written at another address.
        // - The last use of a page must be over before its entry is cleared.
        //
        // SAFETY: As for `read`. The direct map of both kinds of memory is
        // writable. Every edit of the kernel's tables holds the `EDITS` lock,
        // and every edit of a program's tables has exclusive access to its
        // `UserSpace`. So no other edit writes at the same time. The caller
        // guarantees that the new entry is sound.
        unsafe {
            asm!(
                "mov qword ptr [{address}], {entry}",
                address = in(reg) self.entry(table, index),
                entry = in(reg) entry,
                options(nostack, preserves_flags),
            );
        }
    }
}

#[cfg(target_os = "none")]
impl FrameMemory for DirectMapTables {
    unsafe fn copy_from_frame(&self, physical: u64, to: &mut [u8]) {
        let from = (self.direct_map + physical) as *const u8;
        // SAFETY: The direct map has every frame of the frame allocator. The caller
        // guarantees that the bytes are in one of them, and that nothing writes to
        // them now. `to` is memory of the kernel, so it is in no frame of a program.
        unsafe { from.copy_to_nonoverlapping(to.as_mut_ptr(), to.len()) };
    }

    unsafe fn copy_to_frame(&mut self, physical: u64, from: &[u8]) {
        let to = (self.direct_map + physical) as *mut u8;
        // SAFETY: As above. The direct map of the frames is writable, and the caller
        // guarantees that nothing else uses the bytes now.
        unsafe { to.copy_from_nonoverlapping(from.as_ptr(), from.len()) };
    }
}

#[cfg(target_os = "none")]
// SAFETY: `cpu::flush_page` removes every translation of the page that the CPU
// core has. No other core runs.
unsafe impl LiveTables for DirectMapTables {
    fn flush(&mut self, address: u64) {
        cpu::flush_page(address);
    }
}

/// What has changed in the active page tables since the start.
#[cfg(target_os = "none")]
struct Edits {
    /// How many guard pages were unmapped.
    guard_pages: usize,
}

/// The physical address of the top-level table that [`init`] built, and 0 before the
/// CPU uses it. Only `init` writes it, once. No page table is at address 0, because the
/// frame allocator hands out no frame below 1 MiB.
#[cfg(target_os = "none")]
static OWN_ROOT: AtomicU64 = AtomicU64::new(0);

/// Held during every edit of the kernel's tables and during [`init`], so only one
/// of them runs at a time. The frame allocator may be called while it is held, but the lock of
/// the addresses in `range` must not be taken.
#[cfg(target_os = "none")]
static EDITS: SpinLock<Edits> = SpinLock::new(Edits { guard_pages: 0 });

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
        // page. `map_device_page` checked that the page is not memory, so no
        // Rust value lives there. `byte_add` is only for memory that Rust
        // knows, so the offset is added with `wrapping_byte_add`. The read is
        // volatile, because the device sees every access.
        unsafe {
            (self.address as *const u32)
                .wrapping_byte_add(offset)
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
                .wrapping_byte_add(offset)
                .write_volatile(value)
        }
    }
}

/// Maps the 4 KiB page of device registers at the physical address
/// `physical`, uncached, writable and not executable, and returns it.
///
/// The page is in the range for kernel memory, with a guard page on each side.
/// So code that runs past the end of other memory cannot reach the registers.
///
/// Refused, with nothing mapped, if:
///
/// - [`init`] has not switched to Ferux's own page tables yet;
/// - `physical` is not page-aligned, or beyond what the CPU can address;
/// - the memory map lists the page as anything but reserved, because then it
///   may be memory that Rust code uses, or that the direct map already maps
///   with a different caching type;
/// - the page is in the kernel image, in the framebuffer or in a module, also
///   if the memory map does not list them;
/// - no-execute protection is off, or PAT entry 3 does not mean uncached;
/// - there is no memory map;
/// - there are not enough free frames for page tables, or not enough free
///   addresses.
#[cfg(target_os = "none")]
pub fn map_device_page(physical: u64) -> Result<DevicePage, Error> {
    if !own_tables_active() {
        return Err(Error::NotReady);
    }
    if !physical.is_multiple_of(PAGE_SIZE) {
        return Err(Error::NotAligned);
    }
    if physical >> cpu::physical_address_bits() != 0 {
        return Err(Error::AddressTooHigh);
    }
    let regions = boot::memory_map().map_err(|_| Error::NoMemoryMap)?;
    let image = physical_range(boot::kernel_image())?;
    let framebuffer = match boot::framebuffer_range() {
        Some(addresses) => Some(physical_range(addresses)?),
        None => None,
    };
    let modules = boot::module_pages();
    check_device_page(regions, &image, framebuffer.as_ref(), modules, physical)?;
    if !cpu::no_execute_enabled() {
        return Err(Error::NoExecuteOff);
    }
    // Without a PAT, the two cache bits mean uncached by themselves.
    if cpu::page_attribute_table().is_some_and(|pat| !Cache::Uncached.is_set_in(pat)) {
        return Err(Error::PatNotUncached);
    }

    // SAFETY: The memory map lists the page as reserved or not at all, and the
    // page is not in the kernel image, the framebuffer or a module. So it
    // cannot be memory that Rust code uses. Ferux's own page tables are active,
    // and their direct map leaves such pages out. So no other mapping gives the
    // page a different caching type.
    let address = unsafe { pages::map_device(physical)? };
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

// SAFETY: The contents are private, and no code writes them. Only
// `cpu::target`, in test kernels, reads one. So sharing a guard page between
// threads is sound.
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
/// If it runs before [`init`], the new tables leave the page out, also in the
/// direct map. If it runs after [`init`], the direct map keeps the page.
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
    let mut edits = EDITS.lock();
    let (mut tables, root) = DirectMapTables::active(&edits)?;
    // SAFETY: The contents of a `GuardPage` are private, and no Rust code
    // reads or writes them. Only `cpu::target`, in test kernels, reads one
    // with `asm!`, and expects the page fault that it gets after this. The
    // page holds nothing else: a `GuardPage` is page-aligned and one page
    // large, and its `UnsafeCell` keeps the compiler from placing it in the
    // same memory as a constant. `active` returned `root` as the top-level
    // table of `tables`.
    unsafe { unmap(&mut tables, root, address)? };
    cpu::flush_page(address);
    edits.guard_pages += 1;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::entry::{LARGE, WRITABLE};
    use super::fixtures::{FakeTables, KERNEL, LEVEL_1, LEVEL_2, ROOT, hierarchy, region};
    use super::*;

    /// The registers of QEMU's default CPU when Limine starts the kernel.
    fn qemu_cpu() -> CpuState {
        CpuState {
            cr0: 0x8001_0011,
            cr4: 0x20,
            efer: 0xd00,
            has_no_execute: true,
            pat: Some(0x0000_0105_0007_0406),
        }
    }

    #[test]
    fn the_cpu_state_that_limine_sets_up_is_accepted() {
        assert_eq!(qemu_cpu().check(), Ok(()));
    }

    #[test]
    fn every_unexpected_cpu_state_is_refused() {
        type Change = fn(&mut CpuState);
        let changes: [(Change, InitError); 9] = [
            (
                |cpu| cpu.has_no_execute = false,
                InitError::NoExecuteUnsupported,
            ),
            (|cpu| cpu.efer = 0x500, InitError::NoExecuteOff),
            (|cpu| cpu.cr0 = 0x8000_0011, InitError::WriteProtectOff),
            (|cpu| cpu.cr4 = 0x1020, InitError::FiveLevelPaging),
            (|cpu| cpu.cr4 = 0xa0, InitError::UnexpectedCr4(Hex(0xa0))),
            (
                |cpu| cpu.cr4 = 0x2_0020,
                InitError::UnexpectedCr4(Hex(0x2_0020)),
            ),
            (|cpu| cpu.pat = None, InitError::NoPat),
            // The power-on layout, without write-combining in entry 5.
            (
                |cpu| cpu.pat = Some(0x0007_0406_0007_0406),
                InitError::UnexpectedPat(Hex(0x0007_0406_0007_0406)),
            ),
            (|cpu| cpu.pat = Some(0), InitError::UnexpectedPat(Hex(0))),
        ];
        for (change, error) in changes {
            let mut cpu = qemu_cpu();
            change(&mut cpu);
            assert_eq!(cpu.check(), Err(error));
        }
    }

    #[test]
    fn errors_show_addresses_in_hexadecimal() {
        let error = InitError::CheckFailed(Hex(0xffff_ffff_8000_1000));
        assert_eq!(format!("{error:?}"), "CheckFailed(0xffffffff80001000)");
    }

    #[test]
    fn absent_image_pages_must_be_guard_pages() {
        let check =
            |pages: &[u64], guard_pages| check_absent_pages(pages.iter().copied(), guard_pages);
        assert_eq!(check(&[], 0), Ok(()));
        assert_eq!(check(&[0x5000], 1), Ok(()));
        assert_eq!(check(&[0x5000, 0x9000], 2), Ok(()));
        let refused = |pages, guard_pages, first| {
            Err(InitError::ImageNotMapped {
                pages,
                guard_pages,
                first: Hex(first),
            })
        };
        assert_eq!(check(&[0x5000], 0), refused(1, 0, 0x5000));
        assert_eq!(check(&[0x5000, 0x9000], 1), refused(2, 1, 0x5000));
        assert_eq!(check(&[], 1), refused(0, 1, 0));
    }

    #[test]
    fn device_pages_must_not_be_the_image_the_framebuffer_or_a_module() {
        // The memory map lists none of them.
        let map = [region(0, 0x9_f000, MemoryKind::Usable)];
        let image = 0xa02_4000..0xa05_9000;
        // The framebuffer need not start and end at a page.
        let framebuffer = 0x8000_0800..0x803e_8800;
        let check = |framebuffer, physical| {
            let modules = [0..0, 0xa10_0000..0xa10_3000];
            check_device_page(map.iter().copied(), &image, framebuffer, &modules, physical)
        };
        // The first and the last page of each one, then the pages around them.
        for page in [
            0xa02_4000,
            0xa05_8000,
            0x8000_0000,
            0x803e_8000,
            0xa10_0000,
            0xa10_2000,
        ] {
            let result = check(Some(&framebuffer), page);
            assert_eq!(result, Err(Error::NotDeviceMemory), "{page:#x}");
        }
        for page in [
            0xa02_3000,
            0xa05_9000,
            0x7fff_f000,
            0x803e_9000,
            0xa0f_f000,
            0xa10_3000,
        ] {
            assert_eq!(check(Some(&framebuffer), page), Ok(()), "{page:#x}");
        }
        assert_eq!(check(None, 0x8000_0000), Ok(()), "without a framebuffer");
        assert_eq!(check(None, 0xa02_4000), Err(Error::NotDeviceMemory));
    }

    #[test]
    fn physical_pages_round_out() {
        let direct_map = 0xffff_8000_0000_0000;
        let pages = |start, end| {
            let addresses = direct_map + start..direct_map + end;
            physical_pages(&addresses, direct_map)
        };
        let framebuffer = 0x8000_0000..0x803e_8000;
        assert_eq!(pages(0x8000_0000, 0x803e_8000), Some(framebuffer));
        assert_eq!(pages(0x1fff, 0x3001), Some(0x1000..0x4000));
        assert_eq!(physical_pages(&(0x1000..0x2000), direct_map), None);
    }

    #[test]
    fn device_pages_must_not_be_memory() {
        let map = [
            region(0, 0x9_f000, MemoryKind::Usable),
            // Only usable and bootloader memory is always page-aligned.
            region(0xc000_0800, 0x100, MemoryKind::AcpiNvs),
            region(0xf000_0000, 0x10_0000, MemoryKind::Reserved),
            region(0xfd00_0000, 0x40_0000, MemoryKind::Framebuffer),
        ];
        let image = 0xa02_4000..0xa05_9000;
        let check = |physical| check_device_page(map.iter().copied(), &image, None, &[], physical);
        assert_eq!(check(0xfee0_0000), Ok(()), "not listed");
        assert_eq!(check(0xf000_0000), Ok(()), "reserved");
        assert_eq!(check(0x9_e000), Err(Error::NotDeviceMemory), "usable");
        assert_eq!(check(0x9_f000), Ok(()), "right after usable");
        assert_eq!(check(0xc000_0000), Err(Error::NotDeviceMemory), "in part");
        assert_eq!(check(0xfcff_f000), Ok(()), "right before the framebuffer");
        assert_eq!(check(0xfd3f_f000), Err(Error::NotDeviceMemory));
    }

    fn fake_unmap(fake: &mut FakeTables, address: u64) -> Result<(), Error> {
        // SAFETY: This changes only fake tables in a map. The CPU never uses
        // them, so no code uses the page.
        unsafe { unmap(fake, ROOT, address) }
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
    fn guard_pages_fill_exactly_one_page() {
        static GUARD: GuardPage = GuardPage::new();
        assert_eq!(GUARD.address() % PAGE_SIZE, 0);
        assert_eq!(size_of::<GuardPage>() as u64, PAGE_SIZE);
    }
}
