//! The kernel stack, and the guard page below each stack in the kernel image.
//!
//! Limine starts the kernel on a stack of its own, in bootloader-reclaimable
//! memory, with nothing below it that stops an overflow. So the entry point
//! switches to the kernel stack before it runs the kernel's main function.
//!
//! The kernel stack is in the kernel image, with one [`GuardPage`] right
//! below it. So are the stacks for exceptions in [`gdt`]. Once [`protect`] has
//! unmapped the guard pages, a stack overflow touches one of them and the CPU
//! raises a page fault, instead of silently overwriting the memory below the
//! stack.
//!
//! The kernel target uses stack probes: a function whose stack frame is
//! larger than a page first touches each page of the frame, from the top
//! down. So no function can jump over the guard page.

use core::cell::UnsafeCell;
use core::ops::Range;

use crate::cpu::gdt;
#[cfg(target_os = "none")]
use crate::paging;
use crate::paging::{GuardPage, PAGE_SIZE};
use crate::thread;

/// The size of the kernel stack.
pub const KERNEL_STACK_SIZE: usize = 64 * 1024;

/// A guard page and a stack of `SIZE` bytes, in this order, so the guard page
/// is right below the stack. The stack grows down, toward the guard page.
#[repr(C, align(4096))]
pub(crate) struct GuardedStack<const SIZE: usize> {
    guard: GuardPage,
    memory: UnsafeCell<[u8; SIZE]>,
}

// SAFETY: A shared stack only gives out its addresses and its guard page. Code
// uses the stack memory only as its stack, and Ferux runs on one CPU core. No
// two threads run on the same stack: the kernel switches to its own stack only
// once, and only the main thread keeps it. All other threads have stacks of
// another type. `IST_STACKS` in `cpu::gdt` says why this is true for the
// exception stacks. So sharing a stack between threads is sound.
unsafe impl<const SIZE: usize> Sync for GuardedStack<SIZE> {}

impl<const SIZE: usize> GuardedStack<SIZE> {
    /// A stack, for a `static`.
    pub(crate) const fn new() -> Self {
        // The size of the type is a whole number of pages. So `SIZE` is one
        // too, the stack starts right at the end of the guard page, and its top
        // is page-aligned.
        const { assert!(size_of::<Self>() == PAGE_SIZE as usize + SIZE) };
        Self {
            guard: GuardPage::new(),
            memory: UnsafeCell::new([0; SIZE]),
        }
    }

    /// Returns the address range of the stack, without the guard page. The
    /// stack starts at the end of the range and grows down.
    pub(crate) fn addresses(&'static self) -> Range<u64> {
        let start = self.memory.get() as u64;
        start..start + SIZE as u64
    }

    /// Returns the guard page below the stack.
    pub(crate) fn guard(&'static self) -> &'static GuardPage {
        &self.guard
    }
}

static KERNEL_STACK: GuardedStack<KERNEL_STACK_SIZE> = GuardedStack::new();

/// Returns the address range of the kernel stack. The stack starts at the end
/// of the range and grows down.
pub fn kernel_stack() -> Range<u64> {
    KERNEL_STACK.addresses()
}

/// Returns the address range of the guard page below the kernel stack.
pub fn guard_page() -> Range<u64> {
    let start = KERNEL_STACK.guard().address();
    start..start + PAGE_SIZE
}

/// Returns the name of each stack, as reports show it, and the guard page
/// below that stack.
pub fn guard_pages() -> [(&'static str, &'static GuardPage); 4] {
    let [double_fault, non_maskable_interrupt, machine_check] = gdt::ist_guard_pages();
    [
        ("kernel", KERNEL_STACK.guard()),
        ("double fault", double_fault),
        ("non-maskable interrupt", non_maskable_interrupt),
        ("machine check", machine_check),
    ]
}

/// Returns the name of the stack whose guard page `address` is in, or `None`
/// if it is in none. No code uses these pages, so a fault there means that the
/// stack overflowed.
///
/// The stack of the running thread is just called "thread". A panic report also
/// has a line with the number and the name of the thread.
pub(crate) fn overflowed_stack(address: u64) -> Option<&'static str> {
    let page = address - address % PAGE_SIZE;
    guard_pages()
        .into_iter()
        .find_map(|(name, guard)| (guard.address() == page).then_some(name))
        .or_else(|| (thread::guard_page() == Some(page)).then_some("thread"))
}

/// Unmaps the guard page below each stack, so a stack overflow causes a page
/// fault. Call it once, at boot.
///
/// Refused in the cases that [`paging::unmap_guard_page`] lists. Guard pages
/// that were unmapped before the error stay unmapped. A second call writes
/// nothing and returns [`paging::Error::NotMapped`].
#[cfg(target_os = "none")]
pub fn protect() -> Result<(), paging::Error> {
    guard_pages()
        .into_iter()
        .try_for_each(|(_, guard)| paging::unmap_guard_page(guard))
}

/// Switches to the kernel stack and runs `main` on it. Only
/// [`crate::boot::start`] calls it.
///
/// Panics, still on the old stack, if it was called before. The kernel stack
/// is in use after the first call, and a second switch would overwrite it.
#[cfg(target_os = "none")]
pub(crate) fn run_on_kernel_stack(main: fn() -> !) -> ! {
    use core::sync::atomic::{AtomicBool, Ordering};

    static SWITCHED: AtomicBool = AtomicBool::new(false);
    assert!(
        !SWITCHED.swap(true, Ordering::AcqRel),
        "the kernel switches to its stack only once"
    );
    let top = kernel_stack().end;
    // SAFETY: `SWITCHED` was false, so no code has used the kernel stack yet.
    // The code never returns to the old stack, so nothing that is still on it
    // is used again. The top is page-aligned, so the stack is 16-byte aligned
    // before the `call`, as the calling convention requires. `on_kernel_stack`
    // never returns, and `ud2` stops the CPU core if it did.
    unsafe {
        core::arch::asm!(
            "mov rsp, {top}",
            "call {entry}",
            "ud2",
            top = in(reg) top,
            entry = sym on_kernel_stack,
            in("rdi") main,
            options(noreturn),
        );
    }
}

/// The first function that runs on the kernel stack. It runs `main`.
#[cfg(target_os = "none")]
#[expect(
    improper_ctypes_definitions,
    reason = "only Ferux's own assembly calls it, and only Rust code calls `main`"
)]
extern "C" fn on_kernel_stack(main: fn() -> !) -> ! {
    main()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guard_page_is_right_below_the_stack() {
        let (stack, guard) = (kernel_stack(), guard_page());
        assert_eq!(guard.end, stack.start);
        assert_eq!(guard.start % PAGE_SIZE, 0);
        assert_eq!(stack.end % PAGE_SIZE, 0);
        assert_eq!(stack.end - stack.start, 64 * 1024);
    }

    #[test]
    fn an_address_in_a_guard_page_names_the_stack() {
        for (name, guard) in guard_pages() {
            let guard = guard.address();
            assert_eq!(overflowed_stack(guard), Some(name));
            assert_eq!(overflowed_stack(guard + PAGE_SIZE - 1), Some(name));
            // The lowest byte of the stack itself.
            assert_eq!(overflowed_stack(guard + PAGE_SIZE), None);
        }
        assert_eq!(overflowed_stack(guard_page().start), Some("kernel"));
        assert_eq!(overflowed_stack(0), None);
        assert_eq!(overflowed_stack(u64::MAX), None);
    }
}
