//! The stacks of threads.

use core::ops::Range;

use crate::paging::PAGE_SIZE;
use crate::paging::pages::{self, Error, Guards, Pages};

/// The size of the stack of a thread, without its guard pages.
const STACK_SIZE: usize = 64 * 1024;

const _: () = assert!(STACK_SIZE.is_multiple_of(PAGE_SIZE as usize));

/// The stack of a thread, with an unmapped guard page on each side. An overflow
/// touches the lower one, so the CPU raises an exception and no other memory
/// changes.
///
/// Dropping the value frees the memory, so that must not happen while code can
/// still run on the stack.
pub(super) struct Stack {
    pages: Pages,
}

impl Stack {
    /// Allocates a stack.
    ///
    /// Fails if there is not enough memory, and before
    /// [`paging::init`](crate::paging::init). That function needs a loaded IDT,
    /// so while a `Stack` exists, interrupts may be turned on.
    pub(super) fn new() -> Result<Self, Error> {
        let pages = pages::allocate(STACK_SIZE / PAGE_SIZE as usize, Guards::Around)?;
        #[cfg(feature = "measurements")]
        let pages = {
            let mut pages = pages;
            pages.bytes_mut().fill(super::stack_use::UNUSED);
            pages
        };
        Ok(Self { pages })
    }

    /// The addresses of the stack. It starts at the end and grows down.
    pub(super) fn addresses(&self) -> Range<u64> {
        let start = self.pages.address();
        start..start + STACK_SIZE as u64
    }

    /// The address of the guard page below the stack.
    pub(super) fn guard_page(&self) -> u64 {
        self.addresses().start - PAGE_SIZE
    }

    /// The memory of the stack, to write its first contents. Once code runs on
    /// the stack, only that code may use the memory.
    pub(super) fn memory(&mut self) -> &mut [u8] {
        self.pages.bytes_mut()
    }

    /// The contents of the stack. Call it only when the thread has ended and other code
    /// runs.
    #[cfg(feature = "measurements")]
    pub(super) fn contents(&self) -> &[u8] {
        self.pages.bytes()
    }
}
