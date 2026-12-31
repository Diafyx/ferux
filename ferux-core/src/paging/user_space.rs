//! The address space of a program: its own memory in the lower half, and the
//! kernel in the upper half.
//!
//! [`UserSpace::new`] makes an address space that has only the kernel.
//! [`UserSpace::map`] adds memory for the program. Dropping the value gives all
//! of it back, with the page tables.
//!
//! No program runs yet, so the kernel does not use this module. In test kernels,
//! `UserSpace::activate` lets the CPU use an address space for a moment.
//!
//! # When the CPU uses an address space
//!
//! The rules for changing and freeing page tables (see `user`) hold because of
//! this:
//!
//! - Whoever loads the page tables of an address space into CR3 borrows the
//!   [`UserSpace`] for that time, and loads the page tables from before when the
//!   borrow ends. So the compiler refuses to change or drop it in between. As one
//!   more check, dropping it while CR3 has its tables is a panic.
//! - Each load of CR3 drops every translation that the CPU has cached, also those
//!   of the upper levels, because global pages and process-context identifiers are
//!   off (Intel SDM, Volume 3A, "Operations that Invalidate TLBs and
//!   Paging-Structure Caches"). [`paging::init`](super::init) checks that. So
//!   after the second load, the CPU has no translation of the program's memory.
//!
//! Handlers of exceptions and of non-maskable interrupts must not use these
//! functions, as for [`pages`](super::pages).

use super::user::UserTables;
use super::{DirectMapTables, EDITS, Error as PagingError};
use crate::frames::{self, OutOfFrames};
use crate::{boot, cpu};
#[cfg(feature = "user-space-tests")]
use {super::MappedPage, core::arch::asm, core::ptr};

pub use super::entry::Access;
pub use super::user::Error;

/// The address space of one program, and all memory that the program has.
#[must_use = "dropping the address space gives its memory back at once"]
pub struct UserSpace {
    tables: UserTables<'static, DirectMapTables>,
}

impl UserSpace {
    /// Creates an address space without memory for the program. It needs one
    /// frame.
    ///
    /// Refused if [`paging::init`](super::init) has not switched to Ferux's own
    /// page tables yet, or if no frame is free.
    pub fn new() -> Result<Self, PagingError> {
        let kernel_root = EDITS.lock().own_root.ok_or(PagingError::NotReady)?;
        let direct_map = boot::hhdm_offset().ok_or(PagingError::NoDirectMap)?;
        let tables = DirectMapTables {
            direct_map,
            fixed_table: kernel_root,
        };
        // SAFETY:
        // - The direct map has all memory of the frame allocator, and the kernel's
        //   top-level table, which is in a frame.
        // - The CPU uses the tables only while the value is borrowed, and keeps no
        //   translations from them after that (see the module documentation).
        // - `paging::init` made the kernel's tables. No entry of the top-level one
        //   changes after that, which `DirectMapTables` checks, and no table that
        //   they lead to is ever freed.
        let tables = unsafe { UserTables::with_kernel(tables, &frames::ALLOCATOR, kernel_root) }
            .map_err(|OutOfFrames| PagingError::OutOfFrames)?;
        Ok(Self { tables })
    }

    /// Maps `count` pages from `address` on for the program, filled with zeros.
    /// Code in user mode can use them.
    ///
    /// On an error, nothing changed.
    pub fn map(&mut self, address: u64, count: usize, access: Access) -> Result<(), Error> {
        self.tables.map(address, count, access)
    }

    /// Unmaps `count` pages from `address` on, and gives their memory back.
    ///
    /// On an error, nothing changed.
    pub fn unmap(&mut self, address: u64, count: usize) -> Result<(), Error> {
        self.tables.unmap(address, count)
    }

    /// Whether the CPU uses these page tables now.
    fn is_active(&self) -> bool {
        cpu::page_table_root() == self.tables.root()
    }
}

impl Drop for UserSpace {
    /// # Panics
    ///
    /// If the CPU uses the page tables. Freeing them would give the memory of the
    /// tables that it reads to other code. The panic report still works, because
    /// the kernel is in these tables too.
    fn drop(&mut self) {
        // The memory is freed after this function, when `tables` is dropped.
        assert!(
            !self.is_active(),
            "the address space of a program was dropped while the CPU used it"
        );
    }
}

/// Functions for test kernels, until programs can run.
#[cfg(feature = "user-space-tests")]
impl UserSpace {
    /// Calls `f` with every page of the address space, from the lowest address
    /// up. After the pages of the program, these are the pages of the kernel.
    ///
    /// The kernel's page tables are locked while `f` runs, with the same rules as
    /// for [`paging::for_each_page`](super::for_each_page).
    pub fn for_each_page(&self, mut f: impl FnMut(MappedPage)) {
        let _edits = EDITS.lock();
        self.tables.for_each_page(&mut f);
    }

    /// Writes `value` to the memory of the program at `address`, also if the
    /// program itself may only read it. The CPU does not have to use the address
    /// space, because this goes through the direct map.
    ///
    /// # Panics
    ///
    /// If the program has no memory there, or `address` is not a multiple of 8.
    pub fn write(&mut self, address: u64, value: u64) {
        let page = self.page_of_program(address);
        let direct_map = boot::hhdm_offset().expect("`new` needs the direct map");
        let pointer: *mut u64 =
            ptr::with_exposed_provenance_mut((direct_map + page.translate(address)) as usize);
        // SAFETY: The page is open to user mode, so it is a frame that only this
        // address space owns. The direct map has it, writable. No reference to the
        // memory exists, and `self` is borrowed exclusively, so nothing else uses
        // it now. The pointer is aligned, and the 8 bytes are in the page.
        unsafe { pointer.write_volatile(value) };
    }

    /// Lets the CPU use this address space while `f` runs. After that, it uses
    /// the page tables from before again.
    ///
    /// Interrupts are off during that time, so no other thread runs with these
    /// page tables. `f` can use the kernel as always, because the kernel has the
    /// same addresses in every address space.
    pub fn activate<R>(&self, f: impl FnOnce(&ActiveSpace<'_>) -> R) -> R {
        cpu::without_interrupts(|| {
            let before = cpu::page_table_root();
            // SAFETY:
            // - The tables have the kernel at the same addresses as the kernel's
            //   own tables, with the same rights. Every address space has that,
            //   and the kernel uses no address in the lower half.
            // - `self` is borrowed until this function returns, so the tables are
            //   not changed or freed. If `f` panics, the kernel stops, and this
            //   function never returns.
            // - `CpuState::check` made sure that global pages and process-context
            //   identifiers are off.
            unsafe { cpu::load_page_tables(self.tables.root()) };
            let result = f(&ActiveSpace { space: self });
            // SAFETY: As above. The CPU used these tables before, so they are the
            // kernel's, or those of an address space that is borrowed by a call of
            // this function further out.
            unsafe { cpu::load_page_tables(before) };
            result
        })
    }

    /// Drops the address space while the CPU uses it, which must be a panic. Safe
    /// code has no other way to do this.
    pub fn drop_while_active(self) -> ! {
        let _off = cpu::InterruptsOff::new();
        // SAFETY: As in `activate`. The check in `drop` stops the kernel before
        // the tables are freed.
        unsafe { cpu::load_page_tables(self.tables.root()) };
        drop(self);
        panic!("the page tables that the CPU uses are free");
    }

    /// The page of the program that has the 8 bytes at `address`.
    fn page_of_program(&self, address: u64) -> MappedPage {
        assert!(address.is_multiple_of(8), "{address:#x} is not aligned");
        self.tables
            .find(address)
            .filter(|page| page.user)
            .unwrap_or_else(|| panic!("the program has no memory at {address:#x}"))
    }
}

/// An address space that the CPU uses now.
#[cfg(feature = "user-space-tests")]
pub struct ActiveSpace<'a> {
    space: &'a UserSpace,
}

#[cfg(feature = "user-space-tests")]
impl ActiveSpace<'_> {
    /// Reads 8 bytes at an address of the program, as the CPU translates it.
    ///
    /// # Panics
    ///
    /// If the program has no memory there, or `address` is not a multiple of 8.
    pub fn read(&self, address: u64) -> u64 {
        self.space.page_of_program(address);
        let value: u64;
        // SAFETY: The page tables of the address space map the 8 bytes, which are
        // in one page, and the memory is initialized. In ring 0, the CPU may read
        // pages that are open to user mode, because SMAP is off. If the CPU used
        // other tables after all, nothing would be mapped there, and the page fault
        // would stop the kernel. The address means nothing to the compiler, so the
        // read is an `asm!` block. It writes no memory.
        unsafe {
            asm!(
                "mov {value}, qword ptr [{address}]",
                value = out(reg) value,
                address = in(reg) address,
                options(nostack, readonly, preserves_flags),
            );
        }
        value
    }
}
