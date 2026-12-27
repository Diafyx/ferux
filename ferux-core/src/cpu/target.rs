//! Memory that the test kernels access in a way that its page does not allow.
//!
//! Only the test kernels enable the `exception-tests` feature that builds
//! this module.
//!
//! Every [`Target`] starts with a `ud2` instruction, and nothing else uses
//! its memory. If the page tables allow the access, [`Target::write`] and
//! [`Target::run`] panic instead of doing it. If only the CPU allows it, the
//! kernel stops with an invalid opcode exception. A test expects a page fault,
//! so it notices both.
//!
//! Call [`idt::init`](super::idt::init) first. Without Ferux's IDT, the CPU
//! finds no handler for the page fault and resets.

use core::arch::{asm, naked_asm};
use core::cell::UnsafeCell;
use core::mem;

use crate::paging::{self, GuardPage, MappedPage};
use crate::{boot, frames};

/// The bytes of a `ud2` instruction.
const UD2: [u8; 2] = [0x0f, 0x0b];

/// Code that nothing runs. The bytes after `ud2` are not used either. They
/// make the function different from every other one.
// SAFETY: The function has no arguments and returns nothing. If something
// calls it, `ud2` stops the code before the bytes after it.
#[unsafe(naked)]
extern "C" fn unused_code() {
    naked_asm!("ud2", ".ascii \"Ferux target\"")
}

/// A constant that nothing reads. The bytes after `ud2` make it different
/// from every other constant, so the compiler gives it memory of its own.
///
/// It also holds an address, which the loader has to write. Limine leaves the
/// pages of such constants writable, so only Ferux's own page tables make the
/// CPU refuse a write.
static UNUSED_CONSTANT: ([u8; 16], &u8) = (*b"\x0f\x0bFerux constant", &0);

struct Data(UnsafeCell<[u8; 2]>);

// SAFETY: Nothing reads or writes the contents through Rust code. So sharing
// them between threads is sound.
unsafe impl Sync for Data {}

/// A variable that nothing reads.
static UNUSED_DATA: Data = Data(UnsafeCell::new(UD2));

/// An address to access.
#[derive(Clone, Copy, Debug)]
pub struct Target {
    // Private, so that every address is one of those below.
    address: u64,
}

impl Target {
    /// Code in the kernel image.
    pub fn code() -> Self {
        Self {
            address: unused_code as *const () as u64,
        }
    }

    /// A constant with an address in it, in the kernel image.
    pub fn constant() -> Self {
        Self {
            address: &raw const UNUSED_CONSTANT.0 as u64,
        }
    }

    /// A variable in the kernel image.
    pub fn data() -> Self {
        Self {
            address: UNUSED_DATA.0.get() as u64,
        }
    }

    /// A frame of its own, at its address in the direct map. The frame is
    /// never given back.
    ///
    /// # Panics
    ///
    /// If there is no free frame.
    pub fn frame() -> Self {
        let mut frame = frames::allocate().expect("a frame is free");
        frame.bytes_mut()[..UD2.len()].copy_from_slice(&UD2);
        let address = frame.bytes().as_ptr() as u64;
        mem::forget(frame);
        Self { address }
    }

    /// The same memory, at its address in the direct map.
    ///
    /// # Panics
    ///
    /// If the memory is not mapped, or there is no direct map.
    pub fn in_direct_map(self) -> Self {
        let page = self.page();
        let direct_map = boot::hhdm_offset().expect("there is a direct map");
        Self {
            address: direct_map + page.translate(self.address),
        }
    }

    /// The virtual address of the target.
    pub fn address(self) -> u64 {
        self.address
    }

    /// The page of the target, as the CPU's page tables map it now.
    fn page(self) -> MappedPage {
        paging::lookup(self.address)
            .expect("the page tables can be read")
            .expect("the target is mapped")
    }

    /// Writes one byte to the target, whose page must be read-only, so the
    /// CPU raises a page fault.
    ///
    /// # Panics
    ///
    /// If the page tables allow the write, as Limine's do for some targets, or
    /// if the target is not mapped.
    pub fn write(self) -> ! {
        assert!(!self.page().writable, "the target is writable");
        // SAFETY: The page tables make the page read-only, as checked above.
        // So the write faults before it changes memory, and the handler
        // reports that and halts the CPU core. If the CPU allows the write
        // after all, it stores the byte that is there already, the first one
        // of `ud2`, and `ud2` stops the code right after. The block never
        // returns, so it may change every register.
        unsafe {
            asm!(
                "mov byte ptr [{address}], 0x0f",
                "ud2",
                address = in(reg) self.address,
                options(noreturn, nostack),
            )
        }
    }

    /// Jumps to the target, whose page must not be executable, so the CPU
    /// raises a page fault.
    ///
    /// # Panics
    ///
    /// If the page tables allow the CPU to run the target, or if it is not
    /// mapped.
    pub fn run(self) -> ! {
        assert!(!self.page().executable, "the target is executable");
        // SAFETY: The page tables make the page not executable, as checked
        // above. So the CPU faults before it runs an instruction there, and
        // the handler reports that and halts the CPU core. If the CPU runs the
        // target after all, it runs the `ud2` that every target starts with,
        // which has the same end. The block never returns, so it may change
        // every register.
        unsafe {
            asm!(
                "jmp {address}",
                address = in(reg) self.address,
                options(noreturn, nostack),
            )
        }
    }
}

/// Reads the first byte of a guard page. If the page is unmapped, the CPU
/// raises a page fault instead.
pub fn read_guard_page(page: &'static GuardPage) -> u8 {
    let value: u8;
    // SAFETY: The address is that of a static, so the read is inside one
    // object, and nothing writes there. If the page is unmapped, the read
    // faults, and the handler reports that and halts the CPU core.
    unsafe {
        asm!(
            "mov {value}, byte ptr [{address}]",
            value = out(reg_byte) value,
            address = in(reg) page.address(),
            options(nostack, preserves_flags, readonly),
        );
    }
    value
}
