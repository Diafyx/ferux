//! The address space of a program: its own memory in the lower half, and the
//! kernel in the upper half.
//!
//! [`UserSpace::new`] makes an address space that has only the kernel.
//! [`UserSpace::map`] adds memory for the program. [`UserSpace::read`] and
//! [`UserSpace::write`] copy data between the program and the kernel. Dropping the
//! value gives all memory back, with the page tables.
//!
//! [`user_mode::run`](crate::cpu::user_mode::run) runs a program in its address space.
//! In test kernels, `UserSpace::activate` lets the CPU use an address space for a
//! moment.
//!
//! # When the CPU uses an address space
//!
//! The rules for changing and freeing page tables (see `user`) hold because of
//! this:
//!
//! - `while_loaded` loads the page tables of an address space into CR3. It borrows the
//!   [`UserSpace`] for that time, and loads the page tables from before at the end. So
//!   the compiler refuses to change or drop it in between.
//! - An interrupt can end the turn of a thread while its program runs. Then the thread
//!   switch loads the kernel's own tables before the next thread runs, and loads the
//!   tables of the program again when this thread continues (see
//!   [`user_mode`](crate::cpu::user_mode)). The thread is paused inside `while_loaded`,
//!   so its borrow lasts for the whole time. So the tables are still there, and nothing
//!   has changed them.
//! - No other thread ever runs with these tables. As one more check, dropping an
//!   address space while CR3 has its tables is a panic.
//! - Each load of CR3 drops every translation that the CPU has cached, also those
//!   of the upper levels, because global pages and process-context identifiers are
//!   off (Intel SDM, Volume 3A, "Operations that Invalidate TLBs and
//!   Paging-Structure Caches"). [`paging::init`](super::init) checks that. So
//!   after the second load, the CPU has no translation of the program's memory.
//!
//! Handlers of exceptions and of non-maskable interrupts must not use these
//! functions, as for [`pages`](super::pages).

use super::user::UserTables;
use super::{DirectMapTables, Error as PagingError};
use crate::boot;
use crate::cpu::{self, InterruptsOff};
use crate::frames::{self, OutOfFrames};
#[cfg(feature = "user-space-tests")]
use {
    super::{EDITS, MappedPage},
    core::arch::asm,
};

pub use super::entry::Access;
pub use super::user::{CopyError, Error};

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
        let kernel_root = super::own_root().ok_or(PagingError::NotReady)?;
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

    /// Fills `buffer` with the memory of the program from `address` on. The CPU does
    /// not have to use the address space.
    ///
    /// The address and the length can be anything: if the program must not read all
    /// of the bytes itself, the result is an error. Then `buffer` may hold a part of
    /// the data, and must not be used. An empty `buffer` is right at any address.
    ///
    /// Copy data only once, and check the copy. The program can change its memory
    /// before a second copy.
    pub fn read(&self, address: u64, buffer: &mut [u8]) -> Result<(), CopyError> {
        self.tables.read(address, buffer)
    }

    /// Writes `data` to the memory of the program from `address` on. The CPU does
    /// not have to use the address space.
    ///
    /// The address can be anything: if the program must not write all of the bytes
    /// itself, the result is an error. A write can fail after a part of the data was
    /// written: all of it that is in the pages before the wrong one. For
    /// [`CopyError::OutsideRange`], nothing was written. An empty `data` is right at
    /// any address.
    pub fn write(&mut self, address: u64, data: &[u8]) -> Result<(), CopyError> {
        self.tables.write(address, data)
    }

    /// Reads a 32-bit number, with the lowest byte first, as x86-64 stores it. It
    /// can be at any address, also across a page border.
    pub fn read_u32(&self, address: u64) -> Result<u32, CopyError> {
        self.tables.read_u32(address)
    }

    /// As [`read_u32`](Self::read_u32), for a 64-bit number.
    pub fn read_u64(&self, address: u64) -> Result<u64, CopyError> {
        self.tables.read_u64(address)
    }

    /// Lets the CPU use this address space while `f` runs, and then the page tables
    /// from before again.
    ///
    /// `f` can use the kernel as always, because the kernel has the same addresses in
    /// every address space. It gets the guard `off` and must give it back, so interrupts
    /// are off at its start and at its end. In between, only
    /// [`InterruptsOff::while_in_user_mode`] can let another thread run, and then the
    /// thread switch takes care of the page tables.
    pub(crate) fn while_loaded<R>(
        &self,
        off: InterruptsOff,
        f: impl FnOnce(InterruptsOff) -> (InterruptsOff, R),
    ) -> (InterruptsOff, R) {
        let before = cpu::page_table_root();
        // SAFETY:
        // - The tables have the kernel at the same addresses as the kernel's own tables,
        //   with the same rights. Every address space has that, and the kernel uses no
        //   address in the lower half.
        // - `self` is borrowed until this function returns, so the tables are not changed
        //   or freed. If `f` panics, the kernel stops, and this function never returns.
        // - `CpuState::check` made sure that global pages and process-context identifiers
        //   are off.
        unsafe { cpu::load_page_tables(self.tables.root()) };
        let result = f(off);
        // SAFETY: As above. The CPU used these tables before, in this thread, so they are
        // the kernel's, or those of an address space that is borrowed by a call of this
        // function further out.
        unsafe { cpu::load_page_tables(before) };
        result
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

/// Whether the CPU uses the kernel's own page tables now. Every thread must see `true`,
/// except inside [`UserSpace::activate`].
#[cfg(feature = "user-space-tests")]
pub fn kernel_tables_in_use() -> bool {
    super::own_root() == Some(cpu::page_table_root())
}

/// Functions for test kernels.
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

    /// Lets the CPU use this address space while `f` runs. After that, it uses
    /// the page tables from before again.
    ///
    /// Interrupts are off during that time, so no other thread runs with these
    /// page tables. `f` can use the kernel as always, because the kernel has the
    /// same addresses in every address space.
    pub fn activate<R>(&self, f: impl FnOnce(&ActiveSpace<'_>) -> R) -> R {
        let (_off, result) = self.while_loaded(InterruptsOff::new(), |off| {
            (off, f(&ActiveSpace { space: self }))
        });
        result
    }

    /// Writes `data` to the memory of the program from `address` on, also to pages that
    /// the program must not write to, such as those for its code.
    pub fn fill(&mut self, address: u64, data: &[u8]) -> Result<(), CopyError> {
        self.tables.fill(address, data)
    }

    /// Drops the address space while the CPU uses it, which must be a panic. Safe
    /// code has no other way to do this.
    pub fn drop_while_active(self) -> ! {
        let _off = InterruptsOff::new();
        // SAFETY: As in `while_loaded`. The check in `drop` stops the kernel before
        // the tables are freed.
        unsafe { cpu::load_page_tables(self.tables.root()) };
        drop(self);
        panic!("the page tables that the CPU uses are free");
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
    /// If SMAP is on, the CPU refuses this with a page fault, which is fatal. The other
    /// functions of the kernel copy the memory of a program in another way.
    ///
    /// # Panics
    ///
    /// If the program has no memory there, or `address` is not a multiple of 8.
    pub fn read(&self, address: u64) -> u64 {
        assert!(address.is_multiple_of(8), "{address:#x} is not aligned");
        assert!(
            self.space.read_u64(address).is_ok(),
            "the program has no memory at {address:#x}"
        );
        let value: u64;
        // SAFETY: The page tables of the address space map the 8 bytes, which are
        // in one page, and the memory is initialized. If SMAP is on, or if the CPU
        // used other tables after all, the read is a page fault, which stops the
        // kernel. The address means nothing to the compiler, so the read is an `asm!`
        // block. It writes no memory.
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

    /// Writes one byte at an address of the program. SMAP must be on, so the CPU raises
    /// a page fault.
    ///
    /// # Panics
    ///
    /// If SMAP is off, or if the program itself cannot write there.
    pub fn write(&self, address: u64) -> ! {
        assert!(cpu::protection::active().smap, "SMAP is off");
        let page = self.page(address);
        assert!(page.user && page.writable, "the program cannot write there");
        // SAFETY: SMAP is on, as checked above, and nothing in the kernel sets the
        // alignment check flag. So the write faults before it changes memory, and the
        // handler reports that and halts the CPU core. If the CPU allows the write after
        // all, it changes one byte of the program, to which no Rust reference exists, and
        // `ud2` stops the code right after. The block never returns, so it may change every
        // register.
        unsafe {
            asm!(
                "mov byte ptr [{address}], 1",
                "ud2",
                address = in(reg) address,
                options(noreturn, nostack),
            )
        }
    }

    /// Jumps to code of the program, in ring 0. SMEP must be on, so the CPU raises a page
    /// fault.
    ///
    /// # Panics
    ///
    /// If SMEP is off, if the program itself cannot run the code, or if the code does not
    /// start with `ud2`.
    pub fn run(&self, address: u64) -> ! {
        assert!(cpu::protection::active().smep, "SMEP is off");
        let page = self.page(address);
        assert!(
            page.user && page.executable,
            "the program has no code there"
        );
        let mut code = [0; 2];
        let copied = self.space.read(address, &mut code);
        assert!(
            copied.is_ok() && code == [0x0f, 0x0b],
            "the code is not `ud2`"
        );
        // SAFETY: SMEP is on, as checked above, so the CPU faults before it runs an
        // instruction there, and the handler reports that and halts the CPU core. If the
        // CPU runs the code after all, it is `ud2`, which has the same end. The block never
        // returns, so it may change every register.
        unsafe {
            asm!(
                "jmp {address}",
                address = in(reg) address,
                options(noreturn, nostack),
            )
        }
    }

    /// The page of the program at `address`.
    fn page(&self, address: u64) -> MappedPage {
        super::lookup(address)
            .expect("the page tables can be read")
            .expect("the program has memory there")
    }
}
