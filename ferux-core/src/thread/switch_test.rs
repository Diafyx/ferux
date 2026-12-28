//! Tests of the context switch, for test kernels and a unit test.
//!
//! [`hold_registers`] is for test kernels with threads: it keeps known values in all
//! registers while the timer switches threads.
//!
//! The other tests use two stacks: the first one is that of the caller, and the second
//! one is new. [`check_registers`] compares every register that a switch must keep.
//! [`start`] and [`switch`] let a test kernel run its own checks on both stacks.
//!
//! As in the scheduler, the code on both stacks is safe code that shares only what
//! threads may share: the functions are `fn()`, so they have no values from the
//! other stack. But the scheduler does not know the second stack, and the two
//! contexts are for one user at a time. So [`check_registers`], [`start`] and
//! [`switch`] panic once threads are started.

use core::arch::naked_asm;
use core::array;
use core::hint;
#[cfg(target_os = "none")]
use core::ops::Range;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[cfg(target_os = "none")]
use super::context;
use super::context::{Context, around_switch, switch_stacks};
#[cfg(target_os = "none")]
use super::stack::Stack;
use crate::cpu::InterruptsOff;
#[cfg(target_os = "none")]
use crate::paging::pages::Error;
#[cfg(target_os = "none")]
use crate::sync::SpinLock;

/// Where the code of the caller is paused, while the other code runs.
static FIRST: Context = Context::new();

/// Where the code on the second stack is paused.
static SECOND: Context = Context::new();

/// The values that a switch must keep, on the first and on the second stack. Each
/// register gets the pattern plus its own number, and every round has a new
/// pattern. So no register of one stack ever has a value of the other stack, of
/// another register, or of another round.
const FIRST_PATTERN: u64 = 0x1111_1111_0000_0000;
const SECOND_PATTERN: u64 = 0x2222_2222_0000_0000;

/// The registers that a switch must keep, in the order of the bits in
/// [`Registers::changed`].
pub const SAVED_REGISTERS: [&str; 6] = ["RBX", "RBP", "R12", "R13", "R14", "R15"];

/// The registers that did not keep their value, one bit for each.
static CHANGED: AtomicU64 = AtomicU64::new(0);

/// RSP at the first instruction of the function that a new stack runs.
static ENTRY_STACK_POINTER: AtomicU64 = AtomicU64::new(0);

/// What [`check_registers`] saw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Registers {
    /// A bit for each register of [`SAVED_REGISTERS`] that had another value
    /// after a switch, on any of the two stacks. Bit 0 is the first register.
    pub changed: u64,
    /// The stack pointer at the first instruction of the function that ran on the
    /// new stack. The calling convention says that this plus 8 is a multiple of
    /// 16.
    pub entry_stack_pointer: u64,
}

/// Switches `rounds` times to a second stack and back, and compares every register
/// that a switch must keep, on both stacks and after every switch.
///
/// # Panics
///
/// Panics if the code on the second stack of [`start`] has not ended, if a lock is
/// held, in a handler, or if threads are started.
#[cfg(target_os = "none")]
pub fn check_registers(rounds: u64) -> Result<Registers, Error> {
    refuse_threads();
    free();
    let mut stack = Stack::new()?;
    SECOND.prepare(stack.memory(), second_entry);
    // SAFETY: `SECOND` was prepared above with this function, on a stack that
    // nothing else uses, with a guard page below it. `stack` is dropped only after
    // the call. A stack exists, so the IDT is loaded. No thread uses the two
    // contexts, as checked above. An interrupt handler cannot either: `prepare`
    // panics while `SECOND` has paused code, and so does a switch in a handler.
    Ok(unsafe { run_rounds(rounds) })
}

/// Panics if threads are started. Then the timer could let another thread use the
/// two contexts at any moment.
#[cfg(target_os = "none")]
fn refuse_threads() {
    assert!(
        super::current().is_none(),
        "the test of the switch cannot run together with threads"
    );
}

/// Does the work of [`check_registers`] on the stack that [`SECOND`] was prepared
/// with.
///
/// # Safety
///
/// - `SECOND` must be prepared with [`second_entry`], on a stack that nothing else
///   uses until this function returns. No other code may use `FIRST` or `SECOND`
///   in that time.
/// - That stack must have a guard page below it, or be large enough for
///   [`second_side`] and for interrupt handlers.
/// - In a kernel, the IDT must be loaded.
unsafe fn run_rounds(rounds: u64) -> Registers {
    CHANGED.store(0, Ordering::Relaxed);
    ENTRY_STACK_POINTER.store(0, Ordering::Relaxed);
    let off = InterruptsOff::new();
    // One switch more than `rounds`, so that the other side also compares its
    // registers after its last switch that counts.
    for round in 0..=rounds {
        // SAFETY: This code is what `FIRST` stands for, and it stays on its stack
        // until it continues. The caller guarantees that the second stack stays
        // too, and that it cannot overflow into other memory. The second side only
        // uses its own values and atomic ones.
        unsafe { checked_switch(&off, &FIRST, &SECOND, FIRST_PATTERN + round * 8) };
    }
    drop(off);
    // The second side is paused for good now, and its stack can be freed.
    SECOND.take();
    Registers {
        changed: CHANGED.load(Ordering::Relaxed),
        entry_stack_pointer: ENTRY_STACK_POINTER.load(Ordering::Relaxed),
    }
}

/// The function that [`check_registers`] runs on the second stack. It stores its
/// stack pointer before anything can change it, and goes on in [`second_side`].
// SAFETY: The function starts with the stack as its caller left it, and changes no
// register. So `second_side` starts as if the caller had called it, and never
// returns. The static is an atomic value of 8 bytes, and no other code uses it at
// the same time.
#[unsafe(naked)]
extern "sysv64" fn second_entry() -> ! {
    naked_asm!(
        "mov [rip + {entry}], rsp",
        "jmp {second_side}",
        entry = sym ENTRY_STACK_POINTER,
        second_side = sym second_side,
    )
}

/// Switches back to the first stack again and again, and compares the registers
/// each time that it continues. Only [`second_entry`] leads here.
extern "sysv64" fn second_side() -> ! {
    let off = InterruptsOff::new();
    let mut pattern = SECOND_PATTERN;
    loop {
        // SAFETY: This code is what `SECOND` stands for. `run_rounds` has paused
        // the code of `FIRST`, whose stack stays until that code continues. When
        // the second stack is freed, nothing continues this code any more. Both
        // sides only use their own values and atomic ones.
        unsafe { checked_switch(&off, &SECOND, &FIRST, pattern) };
        pattern += 8;
    }
}

/// Switches from `from` to `to` with known values in the registers that must be
/// kept. When `from` continues, marks each register with another value in
/// [`CHANGED`].
///
/// # Safety
///
/// As for `context::switch`.
unsafe fn checked_switch(off: &InterruptsOff, from: &Context, to: &Context, pattern: u64) {
    let expected: [u64; 6] = array::from_fn(|number| pattern + number as u64);
    let mut values = expected;
    around_switch(off, || {
        let (save, next) = (from.slot(), to.take());
        // SAFETY: The caller guarantees what `switch_stacks` needs, as described in
        // `context::switch`. `values` is a local variable that nothing else uses
        // until the call returns.
        unsafe { switch_with_values(save, next, &raw mut values) };
    });
    for (number, (value, expected)) in values.iter().zip(&expected).enumerate() {
        if value != expected {
            CHANGED.fetch_or(1 << number, Ordering::Relaxed);
        }
    }
}

/// Loads the registers that a switch must keep with `values`, calls
/// `switch_stacks`, and writes the registers back to `values` when the code
/// continues.
///
/// # Safety
///
/// As for `switch_stacks`. `values` must be valid for reads and writes until the
/// function returns.
// SAFETY: The function keeps every register that its caller expects to keep: it
// pushes the six registers first and pops them at the end. It has pushed 7 values
// and its return address is on the stack, so RSP is a multiple of 16 before the
// `call`, as the calling convention requires. `save` and `next` are still in RDI
// and RSI there. `switch_stacks` may change RDX, so its value waits on the stack.
#[unsafe(naked)]
unsafe extern "sysv64" fn switch_with_values(save: *mut u64, next: u64, values: *mut [u64; 6]) {
    naked_asm!(
        "push rbp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "push rdx",
        "mov rbx, [rdx]",
        "mov rbp, [rdx + 8]",
        "mov r12, [rdx + 16]",
        "mov r13, [rdx + 24]",
        "mov r14, [rdx + 32]",
        "mov r15, [rdx + 40]",
        "call {switch_stacks}",
        "pop rdx",
        "mov [rdx], rbx",
        "mov [rdx + 8], rbp",
        "mov [rdx + 16], r12",
        "mov [rdx + 24], r13",
        "mov [rdx + 32], r14",
        "mov [rdx + 40], r15",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
        switch_stacks = sym switch_stacks,
    )
}

/// How many threads have loaded their values in [`hold_registers`].
static HOLDERS: AtomicU64 = AtomicU64::new(0);

/// How often all threads together went around the loop there.
static ROUNDS: AtomicU64 = AtomicU64::new(0);

/// Ends that loop.
static LET_GO: AtomicBool = AtomicBool::new(false);

/// Loads all general-purpose registers except RSP with known values, and runs a loop
/// that changes none of them until [`watch_registers`] ends it. So all switches in
/// that time come from the timer. Returns whether every register still has its value
/// at the end.
///
/// The values are `pattern` and the 14 numbers after it. Every thread needs a
/// pattern of its own, so that a register from another thread is noticed.
pub fn hold_registers(pattern: u64) -> bool {
    let expected: [u64; 15] = array::from_fn(|number| pattern + number as u64);
    let mut values = expected;
    // SAFETY: `values` is a local variable that nothing else uses until the call
    // returns.
    unsafe { hold_values(&raw mut values) };
    values == expected
}

/// Waits until `threads` other threads are in [`hold_registers`] and this thread has
/// had `turns` more turns after that. Then lets them go on. Call it only once.
///
/// When all threads take turns, each of the others is paused at least once between
/// two turns of this one.
pub fn watch_registers(threads: u64, turns: u64) {
    while HOLDERS.load(Ordering::Relaxed) < threads {
        hint::spin_loop();
    }
    for _ in 0..turns {
        // The number grows only while another thread runs.
        let rounds = ROUNDS.load(Ordering::Relaxed);
        while ROUNDS.load(Ordering::Relaxed) == rounds {
            hint::spin_loop();
        }
    }
    LET_GO.store(true, Ordering::Relaxed);
}

/// Loads `values` into all general-purpose registers except RSP, waits until
/// [`LET_GO`] is set, and writes the registers back to `values`.
///
/// # Safety
///
/// `values` must be valid for reads and writes until the function returns, and
/// nothing else may use it.
// SAFETY: The function keeps every register that its caller expects to keep: it
// pushes the six registers first and pops them at the end. The address of `values`
// waits on the stack during the loop, because every register has a value then.
// `xchg` takes it back and puts the value of RDI in its place. The first `pop`
// takes that value, so RSP is right for the other six. The statics are atomic
// values. The code uses them only with single instructions, and changes them with a
// `lock` prefix, so it cannot cause a data race.
#[unsafe(naked)]
unsafe extern "sysv64" fn hold_values(values: *mut [u64; 15]) {
    naked_asm!(
        "push rbp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "push rdi",
        "mov rax, [rdi]",
        "mov rbx, [rdi + 8]",
        "mov rcx, [rdi + 16]",
        "mov rdx, [rdi + 24]",
        "mov rsi, [rdi + 32]",
        "mov rbp, [rdi + 40]",
        "mov r8, [rdi + 48]",
        "mov r9, [rdi + 56]",
        "mov r10, [rdi + 64]",
        "mov r11, [rdi + 72]",
        "mov r12, [rdi + 80]",
        "mov r13, [rdi + 88]",
        "mov r14, [rdi + 96]",
        "mov r15, [rdi + 104]",
        "mov rdi, [rdi + 112]",
        "lock inc qword ptr [rip + {holders}]",
        "2:",
        "pause",
        "lock inc qword ptr [rip + {rounds}]",
        "cmp byte ptr [rip + {let_go}], 0",
        "je 2b",
        "xchg rdi, [rsp]",
        "mov [rdi], rax",
        "mov [rdi + 8], rbx",
        "mov [rdi + 16], rcx",
        "mov [rdi + 24], rdx",
        "mov [rdi + 32], rsi",
        "mov [rdi + 40], rbp",
        "mov [rdi + 48], r8",
        "mov [rdi + 56], r9",
        "mov [rdi + 64], r10",
        "mov [rdi + 72], r11",
        "mov [rdi + 80], r12",
        "mov [rdi + 88], r13",
        "mov [rdi + 96], r14",
        "mov [rdi + 104], r15",
        "pop rax",
        "mov [rdi + 112], rax",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
        holders = sym HOLDERS,
        rounds = sym ROUNDS,
        let_go = sym LET_GO,
    )
}

/// The second stack of [`start`], until [`free`].
#[cfg(target_os = "none")]
static STACK: SpinLock<Option<Stack>> = SpinLock::new(None);

/// The function that [`start`] runs on the second stack.
#[cfg(target_os = "none")]
static MAIN: SpinLock<Option<fn()>> = SpinLock::new(None);

/// Whether that function has returned.
#[cfg(target_os = "none")]
static ENDED: AtomicBool = AtomicBool::new(false);

/// Runs `main` on a new second stack, until it calls [`switch`] or returns. Returns
/// the addresses of the stack, without its guard pages. The memory stays in use
/// until [`free`] or the next `start`.
///
/// # Panics
///
/// Panics if an earlier `main` has not returned, if a lock is held, or in a
/// handler.
#[cfg(target_os = "none")]
pub fn start(main: fn()) -> Result<Range<u64>, Error> {
    free();
    let mut stack = Stack::new()?;
    let addresses = stack.addresses();
    SECOND.prepare(stack.memory(), run_main);
    *STACK.lock() = Some(stack);
    *MAIN.lock() = Some(main);
    switch();
    Ok(addresses)
}

/// Pauses the running code and continues the code on the other stack.
///
/// # Panics
///
/// Panics if there is no code to continue, if a lock is held, in a handler, or if
/// threads are started. The two stacks here are not threads. If a thread switched
/// to them, the scheduler would think that the thread still runs.
#[cfg(target_os = "none")]
pub fn switch() {
    refuse_threads();
    let off = InterruptsOff::new();
    // The running code is the one that is not paused.
    let (from, to) = if SECOND.is_paused() {
        (&FIRST, &SECOND)
    } else {
        (&SECOND, &FIRST)
    };
    // SAFETY: Only one of the two pieces of code runs, so `from` stands for the
    // running one. If `to` is not paused, `switch` panics. Both contexts are
    // statics. The first stack is the kernel stack, which is never freed. The
    // second one stays until `free`, which panics if `main` has not returned or if
    // the code after it still runs. Both have a guard page. The two sides share only
    // statics, which are `Sync`, so neither has a reference that the other one
    // breaks. A stack exists, so the IDT is loaded. No thread uses the two contexts,
    // as checked above.
    unsafe { context::switch(&off, from, to) };
}

/// Frees the second stack, if there is one.
///
/// # Panics
///
/// Panics if the code on it has not ended.
#[cfg(target_os = "none")]
pub fn free() {
    let stack = STACK.lock().take();
    if let Some(stack) = stack {
        assert!(
            ENDED.swap(false, Ordering::Relaxed),
            "the code on the second stack has not ended"
        );
        // Nothing can continue that code after this. If `free` was called in an
        // interrupt handler while that code runs its last lines, this panics,
        // because the code is not paused. So the stack is never in use below.
        SECOND.take();
        drop(stack);
    }
}

/// The function that a stack from [`start`] runs. It never returns, because a new
/// stack has nothing to return to.
#[cfg(target_os = "none")]
extern "sysv64" fn run_main() -> ! {
    let main = MAIN.lock().take().expect("`start` has set the function");
    main();
    ENDED.store(true, Ordering::Relaxed);
    switch();
    unreachable!("the code on the second stack continued after its end");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[repr(align(16))]
    struct Memory([u8; 64 * 1024]);

    /// The switch is the same code in a test on the host as in the kernel.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run assembly")]
    fn a_switch_keeps_the_registers_and_aligns_a_new_stack() {
        let mut memory = Box::new(Memory([0; 64 * 1024]));
        SECOND.prepare(&mut memory.0, second_entry);
        // SAFETY: `SECOND` was prepared above, with memory that is used only as the
        // stack until the call returns. 64 KiB is far more than the few small
        // functions there need. No other test uses the two contexts. Windows still
        // has the limits of the first stack, but looks at them only for a panic or
        // for a stack frame of a page or more, and the second side has neither.
        let registers = unsafe { run_rounds(1_000) };
        drop(memory);
        assert_eq!(registers.changed, 0);
        assert_eq!((registers.entry_stack_pointer + 8) % 16, 0);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run assembly")]
    fn held_registers_come_back() {
        let start = |pattern| std::thread::spawn(move || hold_registers(pattern));
        let holders = [start(1 << 32), start(2 << 32)];
        watch_registers(2, 10);
        for holder in holders {
            assert!(holder.join().unwrap());
        }
    }
}
