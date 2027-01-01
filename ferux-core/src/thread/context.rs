//! The context switch: it pauses the running code and continues other code on
//! another stack.
//!
//! For the code that is paused, the switch is a function call that takes long to
//! return. So it has to keep what every function must keep under the System V
//! calling convention: RBX, RBP, R12 to R15 and the stack pointer. The compiler
//! expects every other general-purpose register to change in a call.
//!
//! This is also true for a thread that the timer pauses. There, the handler of the
//! interrupt calls the switch. The registers of the interrupted code are all in the
//! `Frame` that the entry routine of `cpu::idt` has saved on the stack of the
//! thread.
//!
//! [`switch_stacks`] pushes the six registers on the stack of the running code
//! and stores the stack pointer in its [`Context`]. Then it loads the stack
//! pointer of the other code, and takes the registers of that code from its
//! stack. The return address is on the stack too, because of the `call`. So the
//! `ret` at the end returns to where the other code called the switch.
//!
//! Code that runs for the first time never called the switch.
//! [`Context::prepare`] writes the same values to its new stack, with
//! [`start_routine`] as the return address.
//!
//! These parts of the CPU state are not saved:
//!
//! - **The interrupt flag.** Interrupts are off on both sides of a switch.
//!   Whether they come back on is handled in Rust, see [`around_switch`].
//! - **The direction flag.** It is clear at every call and return.
//! - **MXCSR and the control word of the x87 unit.** A function must keep them,
//!   but no code of the kernel changes them. The kernel is built without SSE and
//!   x87 instructions, so there are no such registers to save either. The build
//!   fails if SSE is turned on, see `cpu::idt`.
//! - **The segment registers, CR3 and the TSS.** They are the same for all
//!   kernel code. They are different only while a program runs. If the timer pauses a
//!   thread there, [`switch`] stores them on the stack of the thread and loads the ones
//!   of the kernel, before it changes the stack. It puts them back when the thread
//!   continues (see `cpu::user_mode`).
//! - **The shadow stack pointer.** Shadow stacks are off: Limine starts the
//!   kernel with CR4.CET clear, and nothing sets it.

use core::arch::naked_asm;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::cpu::InterruptsOff;
#[cfg(target_os = "none")]
use crate::cpu::user_mode;

/// The size of what paused code has on its stack: six registers and the address
/// to return to, 8 bytes each.
const SAVED_SIZE: usize = 7 * 8;

/// Where a piece of code is paused.
///
/// A switch writes to it through a raw pointer, and other code may free it while
/// the code that switched away still has its address.
///
/// Ferux has one CPU core, and only `prepare` and the switch use the value, so
/// it needs no other protection. With several cores, a core could continue code
/// that another core is still pausing. Then this needs a lock or a flag.
pub(super) struct Context {
    /// The stack pointer of the paused code. 0 while the code runs, and if there
    /// is none.
    stack_pointer: AtomicU64,
}

impl Context {
    /// The context of code that is running, or of none.
    pub(super) const fn new() -> Self {
        Self {
            stack_pointer: AtomicU64::new(0),
        }
    }

    /// Whether there is paused code to continue.
    pub(super) fn is_paused(&self) -> bool {
        self.stack_pointer.load(Ordering::Relaxed) != 0
    }

    /// Writes the first contents of a new stack. The first switch to this
    /// context then runs `main` on it, with interrupts on.
    ///
    /// # Panics
    ///
    /// Panics if the end of `stack` is not a multiple of 16, if the stack is far
    /// too small, or if there is paused code already.
    pub(super) fn prepare(&self, stack: &mut [u8], main: extern "sysv64" fn() -> !) {
        assert!(!self.is_paused(), "there is paused code already");
        // In the order in which `switch_stacks` takes them off the stack: R15,
        // R14, R13, R12, RBX, RBP and the return address. `start_routine` takes
        // `main` from RBX. A 0 in RBP is the end of the chain of stack frames.
        let main = main as *const () as u64;
        let start = start_routine as *const () as u64;
        let values: [u64; SAVED_SIZE / 8] = [0, 0, 0, 0, main, 0, start];
        let saved = stack
            .last_chunk_mut::<SAVED_SIZE>()
            .expect("the stack has room for the saved values");
        let (slots, _) = saved.as_chunks_mut::<8>();
        for (slot, value) in slots.iter_mut().zip(values) {
            *slot = value.to_ne_bytes();
        }
        // After the last use of `stack`. The cast exposes the pointer, so the
        // code on the stack may use the memory through its address.
        let end = stack.as_mut_ptr_range().end as u64;
        assert!(end.is_multiple_of(16), "the end of a stack is not aligned");
        let stack_pointer = end - SAVED_SIZE as u64;
        self.stack_pointer.store(stack_pointer, Ordering::Relaxed);
    }

    /// Takes the stack pointer out, so that the same code can never be continued
    /// twice.
    ///
    /// # Panics
    ///
    /// Panics if there is no paused code.
    pub(super) fn take(&self) -> u64 {
        let stack_pointer = self.stack_pointer.swap(0, Ordering::Relaxed);
        assert!(stack_pointer != 0, "the code to continue is not paused");
        stack_pointer
    }

    /// Returns the place where a switch stores the stack pointer.
    ///
    /// # Panics
    ///
    /// Panics if there is paused code already, because it would be lost.
    pub(super) fn slot(&self) -> *mut u64 {
        assert!(!self.is_paused(), "there is paused code already");
        self.stack_pointer.as_ptr()
    }
}

/// Does what every switch has to do about interrupts. `change` is the switch
/// itself: it comes back when the code that is running now continues.
///
/// Whether interrupts were on before the guard `off` belongs to this code and
/// not to the CPU core. So the value waits in a local variable, on the stack of
/// this code, and is put back when the code continues. The count of guards stays
/// 1 all the time.
///
/// Code that runs for the first time does not come back here. [`first_run`] does
/// the same for it.
///
/// # Panics
///
/// Panics if the running code has another guard, so if it holds a lock, or if it
/// is an interrupt or exception handler.
pub(super) fn around_switch(off: &InterruptsOff, change: impl FnOnce()) {
    let were_enabled = off.before_switch();
    #[cfg(all(feature = "measurements", target_os = "none"))]
    crate::measure::switch_starts();
    change();
    #[cfg(all(feature = "measurements", target_os = "none"))]
    crate::measure::switch_ends();
    off.after_switch(were_enabled);
}

/// Pauses the running code and continues `to`. Returns when another switch
/// continues `from`. Any other code may have run in between.
///
/// # Panics
///
/// Panics if the running code holds a lock or is a handler, if `to` is not
/// paused, or if `from` has paused code already. `to` is not paused if it is the
/// running code itself.
///
/// Only handlers run on IST stacks, so no code is ever paused on one. The CPU
/// starts the next handler at the top of such a stack again, and would overwrite
/// the paused code.
///
/// # Safety
///
/// - `from` must be the context of the running code, and stay valid until the
///   switch has stored the stack pointer in it. `to` must be valid at the call. Both
///   may be freed after that, because the switch does not use them again.
/// - The stack of the running code must stay mapped, and nothing else may change
///   it, until the code continues. If it is never continued, the stack may be
///   freed once other code runs. Nothing may use the values on it then.
/// - The same must be true for the stack of `to` since it was paused or prepared.
/// - The stack of `to` must have an unmapped guard page below it, or be large
///   enough for everything that runs on it, also for interrupt handlers.
///   Otherwise an overflow changes other memory.
/// - While the running code is paused, other code must not break its references:
///   it must not use a value that the paused code has a `&mut` to, and not change
///   or free one that it has a `&` to. Values that threads may share are fine. For
///   example, a caller must not hold a reference into the scheduler. If a handler
///   calls this, the code that it interrupted is paused too, at any instruction.
/// - If `to` runs for the first time, the IDT must be loaded, because that code
///   starts with interrupts on.
#[cfg(target_os = "none")]
pub(super) unsafe fn switch(off: &InterruptsOff, from: *const Context, to: *const Context) {
    around_switch(off, || {
        let program = user_mode::pause(off);
        // SAFETY: The caller guarantees that both contexts are valid now. A context
        // has only an atomic value, so shared references to it are always allowed.
        // They end with this statement. A reference that lasts until the code
        // continues would count as used, also after the context is freed.
        let (save, next) = unsafe { ((*from).slot(), (*to).take()) };
        // SAFETY: `slot` returns the address of an atomic value, so it is
        // aligned and may be written through a shared reference. The caller
        // guarantees that it stays valid for that long. `next` is from `take`, so
        // a switch or `prepare` stored it, and nothing has continued that code
        // since then. The caller guarantees that the stack of that code still has
        // the values that were stored there and cannot overflow into other
        // memory, and that the stack of the running code stays until the code
        // continues. `off` keeps interrupts off.
        unsafe { switch_stacks(save, next) };
        if let Some(program) = program {
            // SAFETY: `pause` returned it above, on this stack, and this is the first code
            // that runs here since then. `off` keeps interrupts off. Only a device
            // interrupt can pause a thread inside a program, and after it, they stay off
            // until the `iretq` back into the program.
            unsafe { user_mode::resume(off, program) };
        }
    });
}

/// Stores the running code's registers on its stack and its stack pointer at
/// `save`, then continues the code whose stack pointer is `next`.
///
/// # Safety
///
/// - `save` must be valid for a write of 8 bytes, and aligned to 8.
/// - `next` must be a stack pointer that this function or [`Context::prepare`]
///   stored. That code must not have continued since then, and nothing else may
///   have changed its stack.
/// - Both stacks must be as described for `switch`.
/// - In a kernel, interrupts must be off. Shadow stacks must be off everywhere.
// SAFETY: The compiler adds no code to a naked function, so RSP points to the
// return address when the first instruction runs. The function changes no
// register that a caller expects to keep: when the code of `next` continues, the
// pops give it the values that its own pushes stored, in reverse order. RAX, RCX,
// RDX, RSI, RDI and R8 to R11 may change in every call. No instruction here
// changes the direction flag, MXCSR or the control word of the x87 unit. The
// function ends with `ret`.
//
// Up to `mov rsp, rsi`, the code is on the old stack, and all of its memory in
// use is at or above RSP. After it, the same is true for the new stack. So even an
// exception between any two instructions finds a stack that it can use.
#[unsafe(naked)]
pub(super) unsafe extern "sysv64" fn switch_stacks(save: *mut u64, next: u64) {
    naked_asm!(
        "push rbp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        // The first argument, `save`, is in RDI. The second one, `next`, in RSI.
        "mov [rdi], rsp",
        "mov rsp, rsi",
        // From here on, this is the other code.
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
    )
}

/// The first code on a new stack. It calls [`first_run`] with the address of the
/// main function, which [`Context::prepare`] put in place of RBX.
///
/// # Safety
///
/// Only the `ret` of `switch_stacks` may lead here, with the stack that `prepare`
/// wrote.
// SAFETY: After the `ret`, RSP is the end of the stack, a multiple of 16. The
// calling convention wants that before a `call`. The `call` pushes 8 bytes, so
// RSP + 8 is a multiple of 16 at the first instruction of `first_run`. If the
// `ret` led to a Rust function directly, its stack would be off by 8 bytes.
// `first_run` never returns, and `ud2` stops the code if it did.
#[unsafe(naked)]
unsafe extern "sysv64" fn start_routine() {
    naked_asm!(
        "mov rdi, rbx",
        "call {first_run}",
        "ud2",
        first_run = sym first_run,
    )
}

/// The first Rust function on a new stack. It does what [`around_switch`] does
/// after a switch, gives up the guard, and runs `main`.
///
/// New code has no value of its own for the interrupt state. It always starts
/// with interrupts on, also if they were off in the code that was paused.
extern "sysv64" fn first_run(main: extern "sysv64" fn() -> !) -> ! {
    #[cfg(all(feature = "measurements", target_os = "none"))]
    crate::measure::switch_ends();
    let off = InterruptsOff::adopt();
    off.after_switch(true);
    drop(off);
    main()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Never called. The tests only use its address.
    extern "sysv64" fn main() -> ! {
        unreachable!()
    }

    #[repr(align(16))]
    struct Memory([u8; 256]);

    #[test]
    fn a_new_stack_has_what_the_switch_takes_off() {
        // Miri can give a function another address each time that the code names
        // it. So this names `main` only once.
        let main: extern "sysv64" fn() -> ! = main;
        let mut memory = Memory([0xaa; 256]);
        let end = memory.0.as_ptr_range().end as u64;
        let context = Context::new();
        context.prepare(&mut memory.0, main);

        let stack_pointer = context.take();
        assert_eq!(stack_pointer, end - 56);
        let (unused, saved) = memory.0.split_at(256 - 56);
        let (saved, _) = saved.as_chunks::<8>();
        let values: Vec<u64> = saved.iter().map(|v| u64::from_ne_bytes(*v)).collect();
        // Six registers. The fifth one is RBX.
        assert_eq!(values[..6], [0, 0, 0, 0, main as *const () as u64, 0]);
        // The return address. The test of the switch runs the code there.
        assert_ne!(values[6], 0);
        assert_eq!(unused, [0xaa; 256 - 56]);
    }

    #[test]
    #[should_panic(expected = "the end of a stack is not aligned")]
    fn a_stack_with_a_wrong_end_is_refused() {
        let mut memory = Memory([0; 256]);
        Context::new().prepare(&mut memory.0[..248], main);
    }

    #[test]
    #[should_panic(expected = "the code to continue is not paused")]
    fn paused_code_continues_only_once() {
        let mut memory = Memory([0; 256]);
        let context = Context::new();
        context.prepare(&mut memory.0, main);
        context.take();
        context.take();
    }

    #[test]
    #[should_panic(expected = "there is paused code already")]
    fn paused_code_is_not_overwritten() {
        let mut memory = Memory([0; 256]);
        let context = Context::new();
        context.prepare(&mut memory.0, main);
        context.slot();
    }
}
