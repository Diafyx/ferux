//! The kernel stack, with a guard page below it.
//!
//! Limine starts the kernel on a stack of its own, in bootloader-reclaimable
//! memory, with nothing below it that stops an overflow. So the entry point
//! switches to the kernel stack before it runs the kernel's main function.
//!
//! The kernel stack is in the kernel image, with one [`GuardPage`] right
//! below it. Once [`protect`] has unmapped the guard page, a stack overflow
//! touches the guard page and the CPU raises a page fault, instead of
//! silently overwriting the memory below the stack.
//!
//! The kernel target uses stack probes: a function whose stack frame is
//! larger than a page first touches each page of the frame, from the top
//! down. So no function can jump over the guard page.

use core::cell::UnsafeCell;
use core::ops::Range;

#[cfg(target_os = "none")]
use crate::paging;
use crate::paging::{GuardPage, PAGE_SIZE};

/// The size of the kernel stack.
pub const KERNEL_STACK_SIZE: usize = 64 * 1024;

/// The guard page and the stack memory, in this order, so the guard page is
/// right below the stack. The stack grows down, toward the guard page.
#[repr(C, align(4096))]
struct KernelStack {
    guard: GuardPage,
    memory: UnsafeCell<[u8; KERNEL_STACK_SIZE]>,
}

// Both parts are whole pages, so the stack starts right at the end of the
// guard page, and its top is page-aligned.
const _: () = assert!(size_of::<KernelStack>() == PAGE_SIZE as usize + KERNEL_STACK_SIZE);
const _: () = assert!(KERNEL_STACK_SIZE.is_multiple_of(PAGE_SIZE as usize));

// SAFETY: Rust code never creates a reference to the stack memory. Only the
// CPU uses it, as the stack. No code reads or writes the guard page. So
// sharing the stack between threads is sound.
unsafe impl Sync for KernelStack {}

static KERNEL_STACK: KernelStack = KernelStack {
    guard: GuardPage::new(),
    memory: UnsafeCell::new([0; KERNEL_STACK_SIZE]),
};

/// Returns the address range of the kernel stack. The stack starts at the end
/// of the range and grows down.
pub fn kernel_stack() -> Range<u64> {
    let start = KERNEL_STACK.memory.get() as u64;
    start..start + KERNEL_STACK_SIZE as u64
}

/// Returns the address range of the guard page below the kernel stack.
pub fn guard_page() -> Range<u64> {
    let start = KERNEL_STACK.guard.address();
    start..start + PAGE_SIZE
}

/// Unmaps the guard page below the kernel stack, so a stack overflow causes a
/// page fault. Call it once, at boot.
///
/// Refused, with nothing written, in the cases that
/// [`paging::unmap_guard_page`] lists. A second call returns
/// [`paging::Error::NotMapped`].
#[cfg(target_os = "none")]
pub fn protect() -> Result<(), paging::Error> {
    paging::unmap_guard_page(&KERNEL_STACK.guard)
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
    // SAFETY: `SWITCHED` was false, so no code has used the kernel stack yet,
    // and Rust code never creates a reference to it. The code never returns
    // to the old stack, so nothing that is still on it is used again. The
    // top is page-aligned, so the stack is 16-byte aligned before the `call`,
    // as the calling convention requires. `on_kernel_stack` never returns,
    // and `ud2` stops the CPU core if it did.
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
}
