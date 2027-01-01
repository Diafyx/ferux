//! The Interrupt Descriptor Table (IDT) and the CPU exception handlers.
//!
//! When an exception or an interrupt happens, the CPU looks up its vector
//! number, 0 to 255, in the IDT and runs the handler that the entry points
//! to. Vectors 0 to 31 are CPU exceptions, such as a page fault. Vectors 32
//! to 255 are for hardware and software interrupts.
//!
//! Every entry points to a small entry stub. The CPU pushes an error code for
//! some exceptions and not for others, so each stub that gets none pushes a
//! 0 in its place. Then the stub pushes its vector number and jumps to one
//! shared routine. That routine saves every general-purpose register, which
//! makes the stack a [`Frame`], and calls `dispatch` in Rust.
//!
//! If code in user mode causes an exception or makes a system call, `dispatch` lets
//! [`user_mode::run`] return with the frame. The three exceptions with an IST stack
//! mean a problem in the computer or the kernel, so they are fatal there too.
//!
//! For code of the kernel, `dispatch` logs a breakpoint through the function given to
//! [`init`], and returns to the code after it.
//!
//! Interrupts are the same for both. `dispatch` passes the timer line of the legacy PICs
//! (vector 32) to the timer and the keyboard line (vector 33) to the
//! keyboard driver, and ignores spurious interrupts from the PICs and the
//! local APIC (vector 255). Every other exception or interrupt is fatal:
//! `dispatch` panics with a report of the saved state, so the panic handler
//! prints it and halts the CPU core. If CR2 is in the guard page below a
//! stack, the report says which stack overflowed.
//!
//! At the end of an interrupt from a PIC, and nowhere else, `dispatch` gets to
//! `switch_point`, where another thread can continue. The [`Frame`] of the
//! interrupted thread then stays on the stack of that thread, and `dispatch`
//! returns when it is its turn again.
//!
//! The stubs and the routine follow these rules:
//!
//! - Every entry is an interrupt gate, so the CPU disables interrupts before
//!   the stub runs.
//! - Code in user mode can use the breakpoint entry with `int3`, and the entry for
//!   system calls with `int 0x80`. All other entries are closed to `int` instructions
//!   from there. The CPU itself uses every entry, whatever code runs.
//! - The routine loads fixed flags and aligns the stack to 16 bytes before it
//!   calls Rust code. The System V calling convention requires a clear direction
//!   flag. No flag of the interrupted code has an effect on the handler.
//! - The routine does not save SSE registers. The kernel target uses no SSE
//!   registers, and it has no red zone below the stack pointer that the
//!   handler could overwrite.

use core::arch::{asm, naked_asm};
use core::cell::UnsafeCell;
use core::fmt;
use core::mem::{offset_of, size_of};
#[cfg(target_os = "none")]
use core::ops::Range;
use core::sync::atomic::{AtomicBool, Ordering};

use super::gdt::{self, DescriptorTablePointer, IstStack};
use super::interrupts::{HandlerGuard, run_device_handler, switch_point};
use super::user_mode::{self, SYSTEM_CALL_VECTOR};
use crate::{apic, keyboard, pic, stack, timer};

/// The number of vectors, and so of IDT entries.
const VECTORS: usize = 256;

/// The vector of the breakpoint exception, raised by `int3`.
const BREAKPOINT: u64 = 3;

/// The vector of the double fault exception.
const DOUBLE_FAULT: u64 = 8;

/// The vector of the page fault exception.
pub(super) const PAGE_FAULT: u64 = 14;

/// The type and access byte of every entry, without the privilege level:
/// present, 64-bit interrupt gate.
const INTERRUPT_GATE: u64 = 0x8e;

/// The flags that Rust code in a handler starts with. All flags are clear, also
/// the interrupt flag, except bit 1, which is always set.
///
/// When the CPU enters through an interrupt gate, it clears the interrupt flag and
/// the trap flag, but not the direction flag and the alignment check flag. The
/// second one matters because it also turns off the protection of user memory from
/// the kernel (SMAP), on CPUs that have it.
const HANDLER_FLAGS: u64 = 1 << 1;

/// The general-purpose registers, except RSP, as the entry routine saved
/// them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Registers {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
}

/// The state of the CPU when an exception or interrupt happened, as it is
/// on the stack when the handler runs. The order of the fields is the order
/// on the stack, from the lowest address up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Frame {
    /// The general-purpose registers, pushed by the entry routine.
    pub registers: Registers,
    /// The vector number, pushed by the entry stub.
    pub vector: u64,
    /// The error code that the CPU pushed. For vectors without one, the
    /// entry stub pushes 0.
    pub error_code: u64,
    /// The address of the next instruction to run. For a fault, this is the
    /// instruction that caused it. For a breakpoint, it is the instruction
    /// after `int3`.
    pub rip: u64,
    /// The code segment. Only the low 16 bits are the selector.
    pub cs: u64,
    /// The flags register.
    pub rflags: u64,
    /// The stack pointer.
    pub rsp: u64,
    /// The stack segment. Only the low 16 bits are the selector.
    pub ss: u64,
}

impl Registers {
    /// Every register is 0.
    pub const ZERO: Self = Self {
        rax: 0,
        rbx: 0,
        rcx: 0,
        rdx: 0,
        rsi: 0,
        rdi: 0,
        rbp: 0,
        r8: 0,
        r9: 0,
        r10: 0,
        r11: 0,
        r12: 0,
        r13: 0,
        r14: 0,
        r15: 0,
    };
}

impl Frame {
    /// Whether the interrupted code ran in user mode, which is ring 3. The low two
    /// bits of the code segment selector are the ring.
    pub const fn from_user_mode(&self) -> bool {
        self.cs & 0b11 == 3
    }
}

/// The frame is a whole number of 16-byte units. The CPU aligns the stack to
/// 16 bytes before it pushes its part of the frame, so after the entry
/// routine has pushed the rest, the stack is still aligned.
const _: () = assert!(size_of::<Frame>() == 22 * 8 && size_of::<Frame>().is_multiple_of(16));

/// The entry routine does not save the SSE registers, so the kernel must be
/// built without them.
#[cfg(target_os = "none")]
const _: () = assert!(
    !cfg!(target_feature = "sse"),
    "the entry routine does not save the SSE registers"
);

/// The IDT and the breakpoint function.
#[repr(C, align(16))]
struct State {
    idt: [[u64; 2]; VECTORS],
    breakpoint: Option<fn(&Frame)>,
}

struct StateCell(UnsafeCell<State>);

// SAFETY: Only `init` writes the state, and `LOADED` lets it run only once.
// It writes everything before `lidt`, and no handler runs before `lidt`.
// After that, the CPU reads the IDT and `dispatch` reads the breakpoint
// function, and nothing writes either again. Rust code never creates a
// reference to the contents, so sharing the cell between threads is sound.
unsafe impl Sync for StateCell {}

static STATE: StateCell = StateCell(UnsafeCell::new(State {
    idt: [[0; 2]; VECTORS],
    breakpoint: None,
}));

/// Set by the first call to [`init`] that gets past its checks.
static LOADED: AtomicBool = AtomicBool::new(false);

/// Why [`init`] did not load the IDT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitError {
    /// [`gdt::init`] has not run yet. The IDT entries need its kernel code
    /// segment and its IST stacks.
    GdtNotLoaded,
    /// [`init`] was called before. The IDT is loaded only once.
    AlreadyLoaded,
}

/// Whether [`init`] has run.
#[cfg(target_os = "none")]
pub(crate) fn is_loaded() -> bool {
    LOADED.load(Ordering::Acquire)
}

/// Returns the addresses of the IDT that the CPU uses, as the CPU reports
/// them.
#[cfg(target_os = "none")]
pub(crate) fn memory_in_use() -> Range<u64> {
    let mut pointer = DescriptorTablePointer { limit: 0, base: 0 };
    // SAFETY: `sidt` writes 10 bytes to `pointer`, which is a local of that
    // size. It does not change the CPU state.
    unsafe {
        asm!(
            "sidt [{pointer}]",
            pointer = in(reg) &raw mut pointer,
            options(nostack, preserves_flags),
        );
    }
    let start = pointer.base;
    start..start + u64::from(pointer.limit) + 1
}

/// Builds the IDT, with an entry stub for every vector, and loads it. Then
/// turns on the machine check exception, which is off when the kernel starts, and
/// turns off the instructions that programs must not use (see [`user_mode`]).
/// Call it once, at boot, after [`gdt::init`], on the CPU core that boots.
///
/// `breakpoint` runs for each breakpoint (`int3`) in the kernel. When it returns, the code
/// continues after the `int3` instruction. It runs with interrupts disabled.
/// If it waits for a lock that the interrupted code holds, the CPU core
/// hangs. The heap has such a lock, so the function must not allocate or free
/// memory. Nothing checks this. If the function returns without releasing a
/// lock that it took, the kernel panics.
///
/// The double fault, non-maskable interrupt and machine check entries run
/// their handler on their own IST stack.
pub fn init(breakpoint: fn(&Frame)) -> Result<(), InitError> {
    if !gdt::is_loaded() {
        return Err(InitError::GdtNotLoaded);
    }
    if LOADED.swap(true, Ordering::AcqRel) {
        return Err(InitError::AlreadyLoaded);
    }

    let state = STATE.0.get();
    for (vector, stub) in STUBS.iter().flatten().enumerate() {
        let entry = idt_entry(vector, *stub as usize as u64);
        // SAFETY: `state` points to a static, so it is valid. `LOADED` was
        // false, so this is the only call that gets here. The CPU does not
        // use the IDT yet, and Rust code never creates a reference to the
        // state, so nothing else reads or writes it now. The assignment writes
        // through the pointer, without creating a reference.
        unsafe { (*state).idt[vector] = entry };
    }
    // SAFETY: As for the entries.
    unsafe { (*state).breakpoint = Some(breakpoint) };
    let pointer = DescriptorTablePointer {
        limit: (size_of::<[[u64; 2]; VECTORS]>() - 1) as u16,
        base: state as u64 + offset_of!(State, idt) as u64,
    };

    // SAFETY: The IDT is in a static, so it stays valid for the rest of the
    // run, and nothing writes it again. Every entry is a valid interrupt
    // gate for a stub in the kernel code segment of the GDT that
    // `gdt::init` loaded, and every IST number that an entry uses is set in
    // its TSS. `lidt` only reads `pointer`, a local.
    unsafe {
        asm!(
            "lidt [{pointer}]",
            pointer = in(reg) &raw const pointer,
            options(readonly, nostack, preserves_flags),
        );
    }
    super::enable_machine_checks();
    user_mode::init();
    Ok(())
}

/// Returns the IDT entry for `vector`, which runs the code at `handler`.
const fn idt_entry(vector: usize, handler: u64) -> [u64; 2] {
    gate(handler, ist_stack(vector), privilege_level(vector))
}

/// Returns the two halves of an interrupt gate that runs the code at `handler`
/// in the kernel code segment, on IST stack `ist`, or on the current stack if
/// `ist` is 0. The instructions `int` and `int3` can use the gate only in rings 0
/// to `privilege_level`.
const fn gate(handler: u64, ist: u8, privilege_level: u8) -> [u64; 2] {
    let low = (handler & 0xffff)
        | ((gdt::KERNEL_CODE as u64) << 16)
        | (((ist & 0b111) as u64) << 32)
        | (INTERRUPT_GATE << 40)
        | (((privilege_level & 0b11) as u64) << 45)
        | (((handler >> 16) & 0xffff) << 48);
    [low, handler >> 32]
}

/// Returns the IST stack for a vector, or 0 for the current stack.
const fn ist_stack(vector: usize) -> u8 {
    match vector {
        2 => IstStack::NonMaskableInterrupt as u8,
        8 => IstStack::DoubleFault as u8,
        18 => IstStack::MachineCheck as u8,
        _ => 0,
    }
}

/// Returns the ring number up to which the instructions `int` and `int3` can use
/// the gate of a vector: 3 for the breakpoint and for system calls, so that programs
/// can use `int3` and `int 0x80`, and 0 for all others.
///
/// If a program could use the gate of a page fault with `int 14`, the frame would
/// be off by one entry (see [`has_error_code`]). With the gate of a device, it
/// could pretend that the device sent an interrupt. The CPU ignores this number
/// for exceptions that it raises itself and for interrupts from devices.
const fn privilege_level(vector: usize) -> u8 {
    if vector == BREAKPOINT as usize || vector == SYSTEM_CALL_VECTOR as usize {
        3
    } else {
        0
    }
}

/// Whether an exception or interrupt of code in user mode with this vector ends the run
/// of the program.
///
/// This is so for a system call, and for every exception except the three with an IST
/// stack. These three mean a problem in the computer or the kernel. That is so for a
/// double fault too: the program can cause the first exception, but the second one comes
/// from the IDT, the GDT, the TSS or the stack of the kernel (Intel SDM, Volume 3A,
/// "Double Fault Exception"). All other vectors from 32 on are interrupts from devices.
/// The program goes on after them, as kernel code does. It cannot cause one itself,
/// because `int` cannot use their gates.
const fn ends_run(vector: u64) -> bool {
    vector == SYSTEM_CALL_VECTOR as u64 || vector < 32 && ist_stack(vector as usize) == 0
}

/// Whether the CPU pushes an error code for an exception.
///
/// Only the CPU pushes it. An `int` instruction for one of these vectors
/// pushes none, so its frame would be off by one entry. Ferux never uses
/// `int` with these vectors.
pub(super) const fn has_error_code(vector: u64) -> bool {
    matches!(vector, 8 | 10..=14 | 17 | 21 | 29 | 30)
}

/// The names of the CPU exceptions, by vector.
pub(super) const EXCEPTION_NAMES: [&str; 32] = [
    "divide error",
    "debug",
    "non-maskable interrupt",
    "breakpoint",
    "overflow",
    "bound range exceeded",
    "invalid opcode",
    "device not available",
    "double fault",
    "coprocessor segment overrun",
    "invalid TSS",
    "segment not present",
    "stack-segment fault",
    "general protection fault",
    "page fault",
    "reserved",
    "x87 floating-point error",
    "alignment check",
    "machine check",
    "SIMD floating-point exception",
    "virtualization exception",
    "control protection exception",
    "reserved",
    "reserved",
    "reserved",
    "reserved",
    "reserved",
    "reserved",
    "hypervisor injection exception",
    "VMM communication exception",
    "security exception",
    "reserved",
];

/// Lists the stub rows. Each number is a row.
macro_rules! stub_rows {
    ($($row:literal)*) => {
        [$(stub_row!($row)),*]
    };
}

/// Lists the 16 stubs of one row.
macro_rules! stub_row {
    ($row:literal) => {
        [
            stub::<{ $row * 16 }>,
            stub::<{ $row * 16 + 1 }>,
            stub::<{ $row * 16 + 2 }>,
            stub::<{ $row * 16 + 3 }>,
            stub::<{ $row * 16 + 4 }>,
            stub::<{ $row * 16 + 5 }>,
            stub::<{ $row * 16 + 6 }>,
            stub::<{ $row * 16 + 7 }>,
            stub::<{ $row * 16 + 8 }>,
            stub::<{ $row * 16 + 9 }>,
            stub::<{ $row * 16 + 10 }>,
            stub::<{ $row * 16 + 11 }>,
            stub::<{ $row * 16 + 12 }>,
            stub::<{ $row * 16 + 13 }>,
            stub::<{ $row * 16 + 14 }>,
            stub::<{ $row * 16 + 15 }>,
        ]
    };
}

/// The entry stubs: `STUBS[row][column]` is the stub for vector
/// `16 * row + column`.
const STUBS: [[unsafe extern "C" fn(); 16]; 16] = stub_rows!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15);

/// The entry stub for `VECTOR`. Only the CPU runs it, through the IDT.
///
/// If the CPU pushed no error code, the stub pushes 0 in its place. Then it
/// pushes the vector and jumps to the entry routine.
///
/// # Safety
///
/// Only the CPU may run it, through the IDT entry for `VECTOR`.
// SAFETY: The stub has no prologue, so the stack is exactly what the CPU
// pushed. The two pushes give the layout that `entry_routine` expects, and
// the routine ends with `iretq`, so the stub never returns to a caller.
#[unsafe(naked)]
unsafe extern "C" fn stub<const VECTOR: u8>() {
    naked_asm!(
        ".if {error_code} == 0",
        "push 0",
        ".endif",
        "push {vector}",
        "jmp {entry}",
        error_code = const has_error_code(VECTOR as u64) as u8,
        vector = const VECTOR,
        entry = sym entry_routine,
    )
}

/// The routine that every entry stub jumps to. It saves the general-purpose
/// registers, loads [`HANDLER_FLAGS`], and calls `dispatch` with a pointer to the
/// [`Frame`]. If `dispatch` returns 0, it goes on in [`resume`]. Otherwise a program has
/// ended its run, and it goes on in `user_mode::leave`.
///
/// # Safety
///
/// Only an entry stub may jump to it, with the stack as the stub leaves it.
// SAFETY: The routine has no prologue, so the stack is exactly what the
// stub left. The pushes complete a `Frame`, which RSP points to again before the jump
// to `resume`. `popfq` takes off what the push before it pushed, and leaves
// interrupts off, as they are. RBX keeps the frame address across the call, because
// `dispatch` preserves it, as the calling convention requires. If `dispatch`
// lets other threads run before it returns, the switch keeps RBX, and nothing
// else changes the stack of the paused thread. RAX and RBX are what `leave` needs.
#[unsafe(naked)]
unsafe extern "C" fn entry_routine() {
    naked_asm!(
        "push r15",
        "push r14",
        "push r13",
        "push r12",
        "push r11",
        "push r10",
        "push r9",
        "push r8",
        "push rbp",
        "push rdi",
        "push rsi",
        "push rdx",
        "push rcx",
        "push rbx",
        "push rax",
        // Rust code expects the direction flag to be clear, and the flags of the
        // interrupted code must not matter here. `clac` could clear the alignment
        // check flag, but not every CPU has it. `iretq` restores the interrupted
        // code's flags from the frame.
        "push {flags}",
        "popfq",
        "mov rdi, rsp",
        "mov rbx, rsp",
        // The frame keeps the stack aligned, but a wrong frame from an `int`
        // instruction would not. Align it anyway.
        "and rsp, -16",
        "call {dispatch}",
        "test rax, rax",
        "jnz {leave}",
        "mov rsp, rbx",
        "jmp {resume}",
        flags = const HANDLER_FLAGS,
        dispatch = sym dispatch,
        leave = sym user_mode::leave,
        resume = sym resume,
    )
}

/// Loads all registers from the [`Frame`] at RSP, and continues the code that they
/// belong to.
///
/// # Safety
///
/// Only assembly may jump to it, with interrupts off and with RSP at a [`Frame`]. The
/// registers in the frame must be those of code that may continue now, in its ring.
// SAFETY: The function has no prologue. The pops take the registers off in the order of
// the fields of `Registers`, and `iretq` takes the last five fields of the frame. It never
// returns to a caller.
#[unsafe(naked)]
pub(super) unsafe extern "C" fn resume() {
    naked_asm!(
        "pop rax",
        "pop rbx",
        "pop rcx",
        "pop rdx",
        "pop rsi",
        "pop rdi",
        "pop rbp",
        "pop r8",
        "pop r9",
        "pop r10",
        "pop r11",
        "pop r12",
        "pop r13",
        "pop r14",
        "pop r15",
        // Drop the vector and the error code.
        "add rsp, 16",
        "iretq",
    )
}

/// Handles an exception or interrupt. Only `entry_routine` calls it.
///
/// Returns 0 if the interrupted code continues. If a program has ended its run, returns
/// the stack pointer that `user_mode::enter` has stored in the TSS.
///
/// # Safety
///
/// `frame` must point to the [`Frame`] on the stack, which stays valid and
/// unchanged until this function returns.
unsafe extern "C" fn dispatch(frame: *const Frame) -> u64 {
    // SAFETY: The caller guarantees that `frame` points to a valid frame
    // that nothing changes while this function runs. This includes the time in
    // which the thread is paused in `switch_point`: only the thread itself uses
    // its stack, and it cannot end before it continues.
    let frame = unsafe { &*frame };
    // Declared first, so it is dropped last, when this thread continues.
    #[cfg(all(feature = "measurements", target_os = "none"))]
    let time = {
        let were_enabled = frame.rflags & super::interrupts::INTERRUPT_FLAG != 0;
        crate::measure::HandlerTime::new(were_enabled)
    };
    // Read CR2 first, before anything else can fault and change it. A double
    // fault does not set CR2, but a page fault often causes it, for example
    // when a stack overflow leaves no room for the page fault's frame.
    let cr2 = matches!(frame.vector, PAGE_FAULT | DOUBLE_FAULT).then(read_cr2);
    // A fatal exception never returns from here, so its handler stays counted.
    let handler = HandlerGuard::new();
    if frame.from_user_mode() && ends_run(frame.vector) {
        // Interrupts stay off until `run` has read CR2. `run` also ends the time that is
        // measured here, when it turns them back on.
        #[cfg(all(feature = "measurements", target_os = "none"))]
        core::mem::forget(time);
        // SAFETY: Every gate turns interrupts off, and nothing above turns them on.
        return unsafe { gdt::entry_stack() };
    }
    if frame.vector == BREAKPOINT {
        // SAFETY: `init` wrote the breakpoint function before it loaded the
        // IDT, and nothing writes it again (see `StateCell`). This copies the
        // value without creating a reference.
        if let Some(breakpoint) = unsafe { (*STATE.0.get()).breakpoint } {
            breakpoint(frame);
            return 0;
        }
    }
    if frame.vector == u64::from(apic::SPURIOUS_VECTOR) {
        // A spurious interrupt from the local APIC needs no handling and no
        // end-of-interrupt.
        return 0;
    }
    if pic::line(frame.vector).is_some_and(handle_pic_line) {
        // The PIC has any end-of-interrupt that it needs, and after the next line
        // this handler does not count any more. Both must be true before another
        // thread continues, because this one may be paused for a long time. Without
        // the end-of-interrupt, no tick would arrive in the other thread.
        drop(handler);
        switch_point();
        return 0;
    }
    let stack_overflow = cr2.and_then(stack::overflowed_stack);
    panic!(
        "{}",
        Report {
            frame,
            cr2,
            stack_overflow
        }
    );
}

/// Handles an interrupt on PIC line `line`. Returns `false` for a real
/// interrupt on a line that Ferux does not handle, which is fatal. Such a
/// line is masked, so this only happens if a device or the PIC misbehaves.
fn handle_pic_line(line: u8) -> bool {
    if pic::classify(line) == pic::Kind::Spurious {
        return true;
    }
    let handler: fn() = match line {
        pic::TIMER_LINE => timer::tick,
        pic::KEYBOARD_LINE => keyboard::on_interrupt,
        _ => return false,
    };
    run_device_handler(handler);
    pic::end_of_interrupt(line);
    true
}

/// Returns CR2, which holds the address of the last page fault.
pub(super) fn read_cr2() -> u64 {
    let cr2;
    // SAFETY: Reading CR2 only copies it into a register. It does not change
    // the CPU state, and the kernel runs in ring 0, where it is allowed.
    unsafe { asm!("mov {}, cr2", out(reg) cr2, options(nomem, nostack)) };
    cr2
}

/// The report of a fatal exception or interrupt: what happened, whether a
/// stack overflowed, CR2 for a page fault or a double fault, and the saved
/// state.
///
/// ```text
/// CPU exception: page fault (vector 14), error code 0x0
///   CR2=0xffffffffffffffff
///   RIP=0xffffffff8000c2d7 CS=0x0000000000000008 RFLAGS=0x0000000000000082
///   RSP=0xffffffff80035f90 SS=0x0000000000000010
///   RAX=0x1111111111111111 RBX=0x2222222222222222 RCX=0x3333333333333333
///   ...
/// ```
struct Report<'a> {
    frame: &'a Frame,
    cr2: Option<u64>,
    /// The name of the stack whose guard page CR2 is in.
    stack_overflow: Option<&'static str>,
}

impl fmt::Display for Report<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let frame = self.frame;
        match EXCEPTION_NAMES.get(frame.vector as usize) {
            Some(name) => write!(f, "CPU exception: {name} (vector {})", frame.vector)?,
            None => write!(f, "unexpected interrupt (vector {})", frame.vector)?,
        }
        if has_error_code(frame.vector) {
            write!(f, ", error code {:#x}", frame.error_code)?;
        }
        if let Some(stack) = self.stack_overflow {
            write!(f, "\n  {stack} stack overflow: CR2 is in the guard page")?;
        }
        if let Some(cr2) = self.cr2 {
            write!(f, "\n  CR2={cr2:#018x}")?;
        }
        // The CPU stores each selector in 8 bytes. Only the low 16 bits are
        // the selector.
        write!(
            f,
            "\n  RIP={:#018x} CS={:#018x} RFLAGS={:#018x}",
            frame.rip,
            frame.cs & 0xffff,
            frame.rflags
        )?;
        write!(
            f,
            "\n  RSP={:#018x} SS={:#018x}",
            frame.rsp,
            frame.ss & 0xffff
        )?;
        write!(f, "\n{}", frame.registers)
    }
}

impl fmt::Display for Registers {
    /// Writes the registers in five lines of three, each line indented by two
    /// spaces, with no line break at the end.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let rows = [
            [("RAX", self.rax), ("RBX", self.rbx), ("RCX", self.rcx)],
            [("RDX", self.rdx), ("RSI", self.rsi), ("RDI", self.rdi)],
            [("RBP", self.rbp), ("R8 ", self.r8), ("R9 ", self.r9)],
            [("R10", self.r10), ("R11", self.r11), ("R12", self.r12)],
            [("R13", self.r13), ("R14", self.r14), ("R15", self.r15)],
        ];
        for (index, row) in rows.iter().enumerate() {
            if index > 0 {
                f.write_str("\n")?;
            }
            let [(a, va), (b, vb), (c, vc)] = row;
            write!(f, "  {a}={va:#018x} {b}={vb:#018x} {c}={vc:#018x}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(vector: u64, error_code: u64) -> Frame {
        Frame {
            registers: Registers {
                rax: 0x1111_1111_1111_1111,
                rbx: 0x2222_2222_2222_2222,
                rcx: 0x3333_3333_3333_3333,
                rdx: 0x4444_4444_4444_4444,
                rsi: 0x5555_5555_5555_5555,
                rdi: 0x6666_6666_6666_6666,
                rbp: 0x7777_7777_7777_7777,
                r8: 0x8888_8888_8888_8888,
                r9: 0x9999_9999_9999_9999,
                r10: 0xaaaa_aaaa_aaaa_aaaa,
                r11: 0xbbbb_bbbb_bbbb_bbbb,
                r12: 0xcccc_cccc_cccc_cccc,
                r13: 0xdddd_dddd_dddd_dddd,
                r14: 0xeeee_eeee_eeee_eeee,
                r15: 0xffff_ffff_ffff_ffff,
            },
            vector,
            error_code,
            rip: 0xffff_ffff_8000_a1b2,
            cs: 0xdead_0000_0000_0008,
            rflags: 0x46,
            rsp: 0xffff_8000_0fe3_ff28,
            ss: 0x10,
        }
    }

    const REGISTER_LINES: &str = "
  RAX=0x1111111111111111 RBX=0x2222222222222222 RCX=0x3333333333333333
  RDX=0x4444444444444444 RSI=0x5555555555555555 RDI=0x6666666666666666
  RBP=0x7777777777777777 R8 =0x8888888888888888 R9 =0x9999999999999999
  R10=0xaaaaaaaaaaaaaaaa R11=0xbbbbbbbbbbbbbbbb R12=0xcccccccccccccccc
  R13=0xdddddddddddddddd R14=0xeeeeeeeeeeeeeeee R15=0xffffffffffffffff";

    #[test]
    fn page_fault_report_has_the_error_code_and_cr2() {
        let report = Report {
            frame: &frame(14, 0x2),
            cr2: Some(0xffff_ffff_ffff_f000),
            stack_overflow: None,
        };
        let expected = format!(
            "CPU exception: page fault (vector 14), error code 0x2
  CR2=0xfffffffffffff000
  RIP=0xffffffff8000a1b2 CS=0x0000000000000008 RFLAGS=0x0000000000000046
  RSP=0xffff80000fe3ff28 SS=0x0000000000000010{REGISTER_LINES}"
        );
        assert_eq!(report.to_string(), expected);
    }

    #[test]
    fn stack_overflow_report_says_so_before_cr2() {
        let report = Report {
            frame: &frame(8, 0),
            cr2: Some(0xffff_ffff_8001_3ff8),
            stack_overflow: Some("kernel"),
        };
        let expected = format!(
            "CPU exception: double fault (vector 8), error code 0x0
  kernel stack overflow: CR2 is in the guard page
  CR2=0xffffffff80013ff8
  RIP=0xffffffff8000a1b2 CS=0x0000000000000008 RFLAGS=0x0000000000000046
  RSP=0xffff80000fe3ff28 SS=0x0000000000000010{REGISTER_LINES}"
        );
        assert_eq!(report.to_string(), expected);
    }

    #[test]
    fn report_without_an_error_code_leaves_it_out() {
        let report = Report {
            frame: &frame(6, 0),
            cr2: None,
            stack_overflow: None,
        };
        let text = report.to_string();
        assert!(text.starts_with("CPU exception: invalid opcode (vector 6)\n  RIP="));
        assert!(!text.contains("error code") && !text.contains("CR2"));
        assert!(text.ends_with(REGISTER_LINES));
    }

    #[test]
    fn vectors_above_31_are_unexpected_interrupts() {
        let report = Report {
            frame: &frame(48, 0),
            cr2: None,
            stack_overflow: None,
        };
        assert!(
            report
                .to_string()
                .starts_with("unexpected interrupt (vector 48)\n")
        );
    }

    #[test]
    fn error_codes_match_the_cpu_manuals() {
        let with_code: Vec<u64> = (0..VECTORS as u64).filter(|&v| has_error_code(v)).collect();
        assert_eq!(with_code, [8, 10, 11, 12, 13, 14, 17, 21, 29, 30]);
    }

    #[test]
    fn named_vectors_match_their_constants() {
        assert_eq!(EXCEPTION_NAMES[BREAKPOINT as usize], "breakpoint");
        assert_eq!(EXCEPTION_NAMES[PAGE_FAULT as usize], "page fault");
        assert_eq!(EXCEPTION_NAMES[2], "non-maskable interrupt");
        assert_eq!(EXCEPTION_NAMES[8], "double fault");
        assert_eq!(EXCEPTION_NAMES[18], "machine check");
    }

    #[test]
    fn gate_has_the_handler_selector_ist_type_and_privilege_level() {
        let [low, high] = gate(0x1122_3344_5566_7788, 2, 0);
        assert_eq!(low, 0x5566_8e02_0008_7788);
        assert_eq!(high, 0x1122_3344);
        let [low, high] = gate(0x1122_3344_5566_7788, 0, 3);
        assert_eq!(low, 0x5566_ee00_0008_7788);
        assert_eq!(high, 0x1122_3344);
    }

    #[test]
    fn only_breakpoints_and_system_calls_are_open_to_user_mode() {
        for vector in 0..VECTORS {
            let [low, _] = idt_entry(vector, 0xffff_ffff_8000_a1b2);
            let expected = if matches!(vector, 3 | 0x80) { 3 } else { 0 };
            assert_eq!((low >> 45) & 0b11, expected, "privilege level of {vector}");
            assert_eq!((low >> 47) & 1, 1, "{vector} is present");
            assert_eq!((low >> 40) & 0x1f, 0x0e, "{vector} is an interrupt gate");
            assert_eq!((low >> 16) & 0xffff, 0x08, "{vector} runs in ring 0");
        }
    }

    #[test]
    fn a_frame_knows_whether_it_is_from_user_mode() {
        // The high bits of the saved selector can have any value.
        for high in [0, 0xdead_0000_0000_0000, 0xffff_ffff_ffff_0000] {
            let from = |selector: u16| {
                let cs = high | u64::from(selector);
                Frame { cs, ..frame(3, 0) }.from_user_mode()
            };
            assert!(!from(gdt::KERNEL_CODE));
            assert!(from(gdt::USER_CODE));
        }
    }

    #[test]
    fn only_three_vectors_switch_stacks() {
        let switching: Vec<(usize, u8)> = (0..VECTORS)
            .map(|v| (v, ist_stack(v)))
            .filter(|&(_, ist)| ist != 0)
            .collect();
        assert_eq!(switching, [(2, 2), (8, 1), (18, 3)]);
    }

    #[test]
    fn system_calls_and_all_exceptions_except_for_three_end_a_run() {
        let others: Vec<u64> = (0..VECTORS as u64).filter(|&v| !ends_run(v)).collect();
        let interrupts = (32..VECTORS as u64).filter(|&v| v != 0x80);
        assert_eq!(
            others,
            [2, 8, 18].into_iter().chain(interrupts).collect::<Vec<_>>()
        );
    }

    #[test]
    fn no_device_has_the_vector_for_system_calls() {
        assert_eq!(pic::line(u64::from(SYSTEM_CALL_VECTOR)), None);
        assert_ne!(SYSTEM_CALL_VECTOR, apic::SPURIOUS_VECTOR);
    }

    #[test]
    fn every_vector_has_its_own_stub() {
        let mut stubs: Vec<usize> = STUBS.iter().flatten().map(|s| *s as usize).collect();
        assert_eq!(stubs.len(), VECTORS);
        stubs.sort_unstable();
        stubs.dedup();
        assert_eq!(stubs.len(), VECTORS);
    }
}
