//! Running the code of a program in user mode, which is ring 3.
//!
//! For the kernel, running a program is a function call. [`run`] loads the
//! registers of the program from a [`UserContext`], and the page tables of its
//! [`UserSpace`], and changes to ring 3. When the program causes an exception or makes a
//! system call, the CPU changes back to ring 0, and `run` returns the reason. The kernel
//! can then change the context and call `run` again, or drop both.
//!
//! So the kernel handles a system call after `run`, in ordinary code: with its own page
//! tables, with interrupts on, and without a frame of the program on its stack.
//!
//! # The way into user mode
//!
//! 1. `run` checks the context, turns interrupts off, and loads the page tables of
//!    the program. Interrupts stay off until step 3.
//! 2. `enter` pushes the registers that a function must keep, and writes its stack
//!    pointer to the TSS. That is where the CPU starts to push when it comes back.
//! 3. It loads the segment registers for programs, and the registers of the program
//!    from a [`Frame`], like the return from an interrupt. The `iretq` at the end
//!    changes to ring 3 and turns interrupts on in the same step.
//!
//! # The way back
//!
//! 1. The CPU turns interrupts off and loads the stack pointer from the TSS. The entry
//!    stub and the entry routine of [`idt`] complete a new [`Frame`] below the registers
//!    from step 2.
//! 2. `dispatch` sees that the frame is from user mode, and returns that stack
//!    pointer to the entry routine, which jumps to `leave`.
//! 3. `leave` copies the frame to the place from which `enter` took the first one,
//!    loads the segment registers of the kernel, takes its registers off the stack,
//!    and returns as if it were the end of `enter`.
//! 4. `run` reads the address of a page fault, loads the page tables of the kernel, and
//!    interrupts come back on.
//!
//! No Rust function is left in the middle: `dispatch` returns first.
//!
//! # Interrupts and other threads
//!
//! An interrupt while a program runs takes the same way into the kernel, but `dispatch`
//! handles it and goes back to the program. If the turn of the thread is over, the switch
//! to the next thread comes first, as for a thread that runs kernel code.
//!
//! Three things on the CPU core then belong to the program: the page tables in CR3, the
//! stack pointer in the TSS, and the segment registers. They wait on the stack of the
//! paused thread, like its other registers:
//!
//! - `pause` stores them right before the stack changes, and loads the page tables and
//!   segments of the kernel. So all kernel code that the next thread runs finds the same
//!   state as always. Such a thread can be new, or run no program at all.
//! - `resume` loads them right after the stack has changed back.
//!
//! Interrupts are off from the interrupt of the program until the `iretq` that goes back
//! to it. So nothing can come from ring 3 in between, and the stack pointer in the TSS is
//! not used before it is right again. A non-maskable interrupt and the other exceptions
//! that can arrive at any time have stacks of their own, and find the kernel at the same
//! addresses in both sets of page tables.
//!
//! # What a program can and cannot do
//!
//! Every value that a program has in a register is harmless, because these rules
//! hold:
//!
//! - The segments are fixed. They are not a part of the context.
//! - `run` refuses an instruction pointer that a program cannot have, because
//!   `iretq` with a bad one faults in ring 0. The CPU does not check the stack pointer
//!   there (Intel SDM, Volume 2A, "IRET"), so any value is fine.
//! - `run` refuses flags that a program cannot set itself. So interrupts are always on
//!   in a program, and I/O ports stay closed: the I/O privilege level is 0, and the TSS
//!   has no I/O permission bitmap.
//! - The only way into the kernel is through the IDT. An `int` instruction can use two
//!   entries, for a breakpoint and for a system call. `init` turns `syscall` and
//!   `sysenter` off. The GDT has no call gate, and `gdt::init` turns off the LDT, the
//!   other table that could have one.
//! - x87, MMX and SSE instructions are off, because nothing saves their registers.
//!   One program could read what another one has left there. `init` sets CR0.EM for
//!   that. AVX is off, because Limine starts the kernel with CR4.OSXSAVE clear.
//!
//! A program that never causes an exception and never makes a system call runs for good.
//! Other threads have their turns meanwhile, but nothing can end the program yet.

use core::arch::x86_64::__cpuid;
use core::arch::{asm, naked_asm};
use core::fmt;
use core::mem::size_of;

use super::IA32_EFER;
use super::gdt;
use super::idt::{self, Frame, Registers};
#[cfg(any(target_os = "none", test))]
use super::interrupts::INTERRUPT_FLAG;
#[cfg(any(target_os = "none", test))]
use crate::paging::USER_ADDRESSES;
#[cfg(target_os = "none")]
use crate::{cpu::InterruptsOff, paging, paging::user_space::UserSpace};

/// The vector for system calls. A program makes one with the instruction `int 0x80`. No
/// device may have this vector.
pub const SYSTEM_CALL_VECTOR: u8 = 0x80;

/// The EFER bit that turns on `syscall` and `sysret`.
const EFER_SCE: u64 = 1 << 0;

/// The CR0 bit that turns off the x87 unit, and MMX and SSE instructions with it.
const CR0_EM: u64 = 1 << 2;

/// The MSR with the code segment for `sysenter`. The instruction faults while it is
/// 0.
const IA32_SYSENTER_CS: u32 = 0x174;

/// The flags of a new program. Bit 1 is always set, and all others are clear.
const NEW_FLAGS: u64 = 1 << 1;

/// The flags that a program can set or clear itself, with `popfq` for example, and
/// the resume flag, which the CPU sets in the saved flags of most exceptions.
///
/// Not in it are the interrupt flag, which is always set in a program, the I/O privilege
/// level, the three flags for virtual 8086 mode, and all reserved bits. The CPU ignores
/// bit 1.
#[cfg(any(target_os = "none", test))]
const PROGRAM_FLAGS: u64 = NEW_FLAGS
    | 1 << 0 // carry
    | 1 << 2 // parity
    | 1 << 4 // auxiliary carry
    | 1 << 6 // zero
    | 1 << 7 // sign
    | 1 << 8 // trap
    | 1 << 10 // direction
    | 1 << 11 // overflow
    | 1 << 14 // nested task
    | 1 << 16 // resume
    | 1 << 18 // alignment check
    | 1 << 21; // identification

/// The registers of a program while it does not run.
///
/// The fields can have any values. [`run`] refuses the ones that are not allowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UserContext {
    /// The general-purpose registers, except RSP.
    pub registers: Registers,
    /// The address of the next instruction.
    pub rip: u64,
    /// The stack pointer. The kernel never uses the stack of a program.
    pub rsp: u64,
    /// The flags, without the interrupt flag. That one is always set while the program
    /// runs, and is not a part of the context.
    pub rflags: u64,
}

/// Why [`run`] refused a [`UserContext`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextError {
    /// The address of the next instruction is not in the range for programs. A
    /// program can cause this itself, with a jump to such an address.
    InstructionPointer,
    /// The flags have a bit that a program cannot set.
    Flags,
}

impl UserContext {
    /// The registers of a new program that starts at `rip`, with the end of its
    /// stack at `rsp`. All other registers are 0, so the program gets no value of
    /// the kernel or of another program.
    pub const fn new(rip: u64, rsp: u64) -> Self {
        Self {
            registers: Registers::ZERO,
            rip,
            rsp,
            rflags: NEW_FLAGS,
        }
    }
}

/// Only kernel builds run programs, and the unit tests check these functions.
#[cfg(any(target_os = "none", test))]
impl UserContext {
    /// Checks that the CPU can load the context in user mode, and that it gives the
    /// program no rights.
    fn check(&self) -> Result<(), ContextError> {
        if !USER_ADDRESSES.contains(&self.rip) {
            return Err(ContextError::InstructionPointer);
        }
        if self.rflags & !PROGRAM_FLAGS != 0 {
            return Err(ContextError::Flags);
        }
        Ok(())
    }

    /// The frame from which `iretq` continues the program.
    fn to_frame(self) -> Frame {
        Frame {
            registers: self.registers,
            vector: 0,
            error_code: 0,
            rip: self.rip,
            cs: u64::from(gdt::USER_CODE),
            rflags: self.rflags | INTERRUPT_FLAG,
            rsp: self.rsp,
            ss: u64::from(gdt::USER_DATA),
        }
    }

    /// The registers in the frame of an exception or a system call of the program.
    fn from_frame(frame: &Frame) -> Self {
        Self {
            registers: frame.registers,
            rip: frame.rip,
            rsp: frame.rsp,
            rflags: frame.rflags & !INTERRUPT_FLAG,
        }
    }
}

/// Why [`run`] returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// The program caused an exception.
    Exception(Exception),
    /// The program made a system call. The next instruction in the context is the one
    /// after `int 0x80`. What the values in the registers mean is not decided here.
    SystemCall,
    /// The program did not run, because its context is not allowed. Nothing changed.
    InvalidContext(ContextError),
}

/// An exception that a program caused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exception {
    /// The vector of the exception, 0 to 31.
    pub vector: u8,
    /// The error code, for exceptions that have one.
    pub error_code: Option<u64>,
    /// For a page fault, the address that the program tried to use. It can be any
    /// address, also one of the kernel.
    pub address: Option<u64>,
}

#[cfg(any(target_os = "none", test))]
impl Exit {
    /// The reason in `frame`, with the value of CR2 after it.
    fn new(frame: &Frame, cr2: u64) -> Self {
        if frame.vector == u64::from(SYSTEM_CALL_VECTOR) {
            Self::SystemCall
        } else {
            Self::Exception(Exception::new(frame, cr2))
        }
    }
}

#[cfg(any(target_os = "none", test))]
impl Exception {
    /// The exception that `frame` is from, with the value of CR2 after it.
    fn new(frame: &Frame, cr2: u64) -> Self {
        Self {
            // `dispatch` returns to `run` only for vectors 0 to 31 and for system calls.
            vector: frame.vector as u8,
            error_code: idt::has_error_code(frame.vector).then_some(frame.error_code),
            address: (frame.vector == idt::PAGE_FAULT).then_some(cr2),
        }
    }
}

impl fmt::Display for Exception {
    /// Writes one line without a line break, for example `page fault (vector 14),
    /// error code 0x4, address 0x0000000000000000`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = idt::EXCEPTION_NAMES
            .get(usize::from(self.vector))
            .unwrap_or(&"unknown");
        write!(f, "{name} (vector {})", self.vector)?;
        if let Some(error_code) = self.error_code {
            write!(f, ", error code {error_code:#x}")?;
        }
        if let Some(address) = self.address {
            write!(f, ", address {address:#018x}")?;
        }
        Ok(())
    }
}

/// Turns off the instructions that a program must not use, although the CPU allows
/// them in ring 3. `idt::init` calls it once, at boot.
///
/// This is for the CPU core that runs it. Once Ferux starts other cores, each must
/// call this too.
pub(super) fn init() {
    // SAFETY: The kernel runs in ring 0, where it may write CR0. All other bits keep
    // their values. The bit makes x87, MMX and SSE instructions fault. The kernel has
    // none, because its target does not use them. `cpu::idt` checks that for SSE. If
    // there were one after all, the exception would be reported, because `idt::init`
    // has loaded the IDT.
    unsafe {
        asm!(
            "mov {cr0}, cr0",
            "or {cr0}, {em}",
            "mov cr0, {cr0}",
            cr0 = out(reg) _,
            em = const CR0_EM,
            options(nostack),
        );
    }
    // CPUID leaf 1, EDX bit 11: the CPU has `sysenter` and its MSRs.
    if __cpuid(1).edx & (1 << 11) != 0 {
        // SAFETY: CPUID reports that the CPU has the MSR. Only `sysenter` and
        // `sysexit` use it, and with the value 0, both fault. The kernel uses neither.
        unsafe { super::write_msr(IA32_SYSENTER_CS, 0) };
    }
    // SAFETY: Every x86-64 CPU has EFER, because long mode is turned on through it. All
    // other bits keep their values. Without SCE, `syscall` and `sysret` cause an invalid
    // opcode exception. The kernel uses neither.
    unsafe { super::write_msr(IA32_EFER, super::read_msr(IA32_EFER) & !EFER_SCE) };
}

/// Runs a program in user mode until it causes an exception or makes a system call, and
/// returns the reason.
///
/// Afterwards, `context` has the registers of the program as they were at that moment. A
/// second call lets the program go on from there. After a system call or a breakpoint
/// (`int3`), that is the next instruction. After most other exceptions, the program
/// tries the same instruction again.
///
/// No exception of a program stops the kernel, except for a double fault, a
/// non-maskable interrupt and a machine check. These three mean a problem in the
/// computer or the kernel.
///
/// Interrupts are on while the program runs, and the timer ends the turn of this thread
/// as always. So other threads run meanwhile. **If the program never causes an exception
/// and never makes a system call, this function never returns**, and nothing can end the
/// program yet.
///
/// # Panics
///
/// Panics if the code may not wait (see [`may_wait`](super::may_wait)): with a spin
/// lock held, with interrupts off, or in a handler.
#[cfg(target_os = "none")]
#[track_caller]
pub fn run(context: &mut UserContext, space: &mut UserSpace) -> Exit {
    // SAFETY: `enter` is what `run_through` asks for.
    unsafe { run_through(enter, context, space) }
}

/// The type of [`enter`]. Test kernels put a function of the same type around it.
#[cfg(target_os = "none")]
type Enter = unsafe extern "sysv64" fn(frame: *mut Frame, entry_stack: *mut u64);

/// Does the work of [`run`] with `enter`.
///
/// # Safety
///
/// `enter` must be [`enter`], or do the same and need nothing more from its caller.
#[cfg(target_os = "none")]
#[track_caller]
unsafe fn run_through(enter: Enter, context: &mut UserContext, space: &mut UserSpace) -> Exit {
    assert!(
        super::may_wait(),
        "a program must not run with a spin lock held, with interrupts off, or in a handler"
    );
    if let Err(error) = context.check() {
        return Exit::InvalidContext(error);
    }
    let mut frame = context.to_frame();
    let (off, cr2) = space.while_loaded(InterruptsOff::new(), |off| {
        off.while_in_user_mode(|| {
            // SAFETY:
            // - `frame` is a local variable that nothing else uses until the call returns.
            //   It has the user segments, and `check` has accepted RIP and the flags.
            // - Interrupts were on, so `idt::init` has run, and `gdt::init` before it. So
            //   the IDT and the TSS are loaded, and `init` has closed the other ways into
            //   the kernel.
            // - The guard has turned interrupts off, and it does not count any more.
            // - The CPU uses the page tables of `space`, also after a switch to other
            //   threads and back (see `resume`). They have the kernel at the same
            //   addresses as always, closed to user mode. Everything that is open to user
            //   mode belongs to the program, and `space` is borrowed exclusively, so no
            //   Rust code uses it meanwhile, in no thread.
            unsafe { enter(&raw mut frame, gdt::entry_stack_slot()) };
            // If a page fault ended the run, this is still its address. Interrupts
            // are off since then, so no other thread has run, whose program could cause
            // a page fault too. A page fault in the kernel is fatal.
            idt::read_cr2()
        })
    });
    drop(off);
    *context = UserContext::from_frame(&frame);
    Exit::new(&frame, cr2)
}

/// Continues the program whose registers are in `frame`. Returns when the program
/// causes an exception or makes a system call, with the new frame in `frame`.
///
/// `entry_stack` is the place in the TSS for the stack pointer that the CPU loads
/// when it leaves ring 3.
///
/// # Safety
///
/// - `frame` must be valid for reads and writes until the function returns, and
///   nothing else may use it. Its segments must be [`gdt::USER_CODE`] and
///   [`gdt::USER_DATA`], its RIP canonical, and the I/O privilege level in its flags must
///   be 0. If the interrupt flag is set in them, a device interrupt can let other threads
///   run before the function returns.
/// - `entry_stack` must be [`gdt::entry_stack_slot`]. The GDT, the TSS and the IDT of
///   Ferux must be loaded, and [`init`] must have run.
/// - Interrupts must be off. No [`InterruptsOff`] guard may count, because an interrupt
///   can end the turn of the thread.
/// - The page tables in use must map the kernel, closed to user mode. No Rust code may
///   rely on memory that is open to user mode until the function returns.
// SAFETY: The function starts like any other one: it pushes the six registers that its
// caller expects to keep. Then it pushes the address of the frame, for `leave`, and
// stores RSP in the TSS. So the CPU pushes the next frame below all of this, and `leave`
// finds it again. Nothing uses the stack in between: `idt::resume` only takes values off
// `frame`, interrupts are off until its `iretq`, and exceptions that can arrive at any time
// have their own stacks. Each interrupt of the program starts at the same place again, and
// has left the stack when the program goes on. If other threads run in between, `resume`
// puts the stack pointer back into the TSS. In 64-bit mode, the base and the limit of DS
// and ES have no effect, and FS and GS get the base 0 that they had. All general-purpose
// registers are loaded from the frame, so no value of the kernel is left in them.
#[cfg(target_os = "none")]
#[unsafe(naked)]
unsafe extern "sysv64" fn enter(frame: *mut Frame, entry_stack: *mut u64) {
    naked_asm!(
        "push rbp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "push rdi",
        "mov [rsi], rsp",
        "mov eax, {user_data}",
        "mov ds, ax",
        "mov es, ax",
        "mov fs, ax",
        "mov gs, ax",
        "mov rsp, rdi",
        "jmp {resume}",
        user_data = const gdt::USER_DATA,
        resume = sym idt::resume,
    )
}

/// The end of [`enter`], when the program has ended its run. The entry routine
/// jumps here with the address of the new frame in RBX, and in RAX the stack pointer
/// that `enter` has stored in the TSS.
///
/// # Safety
///
/// Only the entry routine may jump to it, with these two values, after `dispatch` has
/// returned for a frame from user mode.
// SAFETY: At the address in RAX are the values that `enter` has pushed, because the CPU
// pushes the frame below it. The first one is the address of the frame of `enter`'s
// caller, which is valid for writes until `enter` returns. The new frame is on this stack
// too, below RAX, so the two do not overlap. The entry routine has cleared the direction
// flag, so the copy runs upwards. RSP moves only after the copy, so the new frame is
// never below it. The CPU has set SS to 0 when it left ring 3, and the program can have
// changed DS, ES, FS and GS, so all five get the value that they have in the rest of the
// kernel. The pops are the pushes of `enter` in reverse order, and `ret` returns to its
// caller.
#[unsafe(naked)]
pub(super) unsafe extern "C" fn leave() {
    naked_asm!(
        "mov rdi, [rax]",
        "mov rsi, rbx",
        "mov ecx, {frame_words}",
        "rep movsq",
        "lea rsp, [rax + 8]",
        "mov eax, {kernel_data}",
        "mov ss, ax",
        "mov ds, ax",
        "mov es, ax",
        "mov fs, ax",
        "mov gs, ax",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
        frame_words = const size_of::<Frame>() / 8,
        kernel_data = const gdt::KERNEL_DATA,
    )
}

/// What belongs to a program while it runs, and not to the kernel code of its thread.
#[cfg(target_os = "none")]
pub(crate) struct PausedProgram {
    /// The physical address of its top-level page table.
    tables: u64,
    /// The stack pointer in the TSS for its next exception or interrupt.
    entry_stack: u64,
    /// DS, ES, FS and GS. The program can load the segments for programs, or a null
    /// selector (0 to 3).
    segments: [u16; 4],
}

/// If the running thread is in the middle of a program, stores what belongs to the
/// program, and loads the page tables and segments of the kernel. A thread switch calls
/// this before it changes the stack.
///
/// `_off` shows that interrupts are off. They must stay off until the switch.
#[cfg(target_os = "none")]
pub(crate) fn pause(_off: &InterruptsOff) -> Option<PausedProgram> {
    let tables = super::page_table_root();
    // Without tables of the kernel's own, there are no programs.
    let own = paging::own_root()?;
    if tables == own {
        return None;
    }
    let [ds, es, fs, gs]: [u16; 4];
    // SAFETY: The block only copies four segment registers. The kernel runs in 64-bit
    // mode with flat segments, so DS, ES and SS have no effect on memory accesses, and it
    // does not use FS and GS.
    unsafe {
        asm!(
            "mov {ds:x}, ds",
            "mov {es:x}, es",
            "mov {fs:x}, fs",
            "mov {gs:x}, gs",
            ds = out(reg) ds,
            es = out(reg) es,
            fs = out(reg) fs,
            gs = out(reg) gs,
            options(nomem, nostack, preserves_flags),
        );
    }
    let program = PausedProgram {
        tables,
        // SAFETY: `_off` shows that interrupts are off.
        entry_stack: unsafe { gdt::entry_stack() },
        segments: [ds, es, fs, gs],
    };
    // SAFETY: These are the kernel's own tables, which are never freed. The tables of the
    // program have the kernel at the same addresses, with the same rights, and the kernel
    // uses nothing else. `paging::init` made sure that CR4.PGE and CR4.PCIDE are off.
    unsafe { super::load_page_tables(own) };
    // SAFETY: The CPU has set SS to 0 when it left ring 3. `KERNEL_DATA` is the valid data
    // segment for ring 0 that all five registers have in the rest of the kernel.
    unsafe {
        asm!(
            "mov ss, {data:x}",
            "mov ds, {data:x}",
            "mov es, {data:x}",
            "mov fs, {data:x}",
            "mov gs, {data:x}",
            data = in(reg) gdt::KERNEL_DATA,
            options(nostack, preserves_flags),
        );
    }
    Some(program)
}

/// Loads what belongs to the program again. The thread switch calls this when it has
/// changed back to the stack of the thread that called [`pause`].
///
/// # Safety
///
/// - `program` must be from the last call of [`pause`] in the same thread, and that thread
///   must not have run since then.
/// - Interrupts must stay off until the thread is back in the program.
#[cfg(target_os = "none")]
pub(crate) unsafe fn resume(_off: &InterruptsOff, program: PausedProgram) {
    let PausedProgram {
        tables,
        entry_stack,
        segments: [ds, es, fs, gs],
    } = program;
    // SAFETY: The slot is a field of a static, and only this module writes it, with
    // interrupts off. It need not be 8-byte aligned, so the write is unaligned. The value
    // is from the slot, so `enter` of this thread stored it. The thread is still in that
    // call, so its registers are still at that address.
    unsafe { gdt::entry_stack_slot().write_unaligned(entry_stack) };
    // SAFETY: The thread is still inside `UserSpace::while_loaded`, which borrows the
    // address space. So its tables were not changed or freed. They have the kernel at the
    // same addresses as the kernel's own tables, with the same rights. `paging::init` made
    // sure that CR4.PGE and CR4.PCIDE are off, so the CPU has no old translations.
    unsafe { super::load_page_tables(tables) };
    // SAFETY: The program or `enter` has loaded the same values before. So each is a null
    // selector or a segment for programs in the GDT, which never changes. Ring 0 may load
    // both. The kernel does not need these registers, as in `pause`.
    unsafe {
        asm!(
            "mov ds, {ds:x}",
            "mov es, {es:x}",
            "mov fs, {fs:x}",
            "mov gs, {gs:x}",
            ds = in(reg) ds,
            es = in(reg) es,
            fs = in(reg) fs,
            gs = in(reg) gs,
            options(nostack, preserves_flags),
        );
    }
}

/// The values that [`enter_with_values`] puts into the registers that a function must
/// keep: RBX, RBP and R12 to R15.
#[cfg(all(feature = "user-space-tests", target_os = "none"))]
const KEPT_VALUES: [u32; 6] = [
    0x1b1b_1b1b,
    0x2b2b_2b2b,
    0x3c3c_3c3c,
    0x4d4d_4d4d,
    0x5e5e_5e5e,
    0x6f6f_6f6f,
];

/// The bits that were different in one of these registers after [`enter`].
#[cfg(all(feature = "user-space-tests", target_os = "none"))]
static CHANGED_BITS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Does the same as [`run`], and checks that interrupts are off on the way into user mode,
/// and that the way there and back keeps the registers that a function must keep. Also
/// returns whether the registers were kept. Only one thread at a time may call it.
///
/// # Panics
///
/// As for [`run`].
#[cfg(all(feature = "user-space-tests", target_os = "none"))]
pub fn run_checking_registers(context: &mut UserContext, space: &mut UserSpace) -> (Exit, bool) {
    /// As [`enter`], with the check of the interrupt flag.
    ///
    /// # Safety
    ///
    /// As for [`enter`].
    unsafe extern "sysv64" fn enter_checked(frame: *mut Frame, entry_stack: *mut u64) {
        assert!(
            !super::interrupts_enabled(),
            "interrupts are on right before the entry into user mode"
        );
        // SAFETY: As the caller guarantees.
        unsafe { enter_with_values(frame, entry_stack) };
    }

    // SAFETY: The function only calls `enter`, and keeps the registers of its caller.
    let exit = unsafe { run_through(enter_checked, context, space) };
    let changed = CHANGED_BITS.load(core::sync::atomic::Ordering::Relaxed);
    (exit, changed == 0)
}

/// Calls [`enter`] with [`KEPT_VALUES`] in the registers that it must keep, and stores
/// the bits that are different afterwards in [`CHANGED_BITS`].
///
/// # Safety
///
/// As for [`enter`].
// SAFETY: The function keeps every register that its caller expects to keep: it pushes
// the six registers first and pops them at the end. The arguments stay in RDI and RSI.
// The return address, the six registers and 8 more bytes are on the stack before the
// `call`, so it is aligned to 16 bytes. The static is an atomic value of 8 bytes, and
// interrupts are off, so no other code uses it at the same time.
#[cfg(all(feature = "user-space-tests", target_os = "none"))]
#[unsafe(naked)]
unsafe extern "sysv64" fn enter_with_values(frame: *mut Frame, entry_stack: *mut u64) {
    naked_asm!(
        "push rbp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "sub rsp, 8",
        "mov ebx, {rbx}",
        "mov ebp, {rbp}",
        "mov r12d, {r12}",
        "mov r13d, {r13}",
        "mov r14d, {r14}",
        "mov r15d, {r15}",
        "call {enter}",
        "xor rbx, {rbx}",
        "xor rbp, {rbp}",
        "xor r12, {r12}",
        "xor r13, {r13}",
        "xor r14, {r14}",
        "xor r15, {r15}",
        "or rbx, rbp",
        "or rbx, r12",
        "or rbx, r13",
        "or rbx, r14",
        "or rbx, r15",
        "mov [rip + {changed}], rbx",
        "add rsp, 8",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
        rbx = const KEPT_VALUES[0],
        rbp = const KEPT_VALUES[1],
        r12 = const KEPT_VALUES[2],
        r13 = const KEPT_VALUES[3],
        r14 = const KEPT_VALUES[4],
        r15 = const KEPT_VALUES[5],
        enter = sym enter,
        changed = sym CHANGED_BITS,
    )
}

/// Runs a program while the TSS has no usable stack pointer. So the CPU cannot save the
/// state when the program causes an exception, which gives a double fault. Its handler
/// has a stack of its own, reports it, and halts the CPU core.
///
/// # Panics
///
/// As for [`run`], or if the program did run and an exception came back.
#[cfg(all(feature = "user-space-tests", target_os = "none"))]
pub fn run_without_entry_stack(context: &mut UserContext, space: &mut UserSpace) -> ! {
    /// An address that is not canonical, so the CPU can never write there.
    const NO_STACK: u64 = 0x5555_5555_5555_5550;

    /// As [`enter`], but the TSS gets [`NO_STACK`].
    ///
    /// # Safety
    ///
    /// As for [`enter`].
    unsafe extern "sysv64" fn enter_without_stack(frame: *mut Frame, entry_stack: *mut u64) {
        let mut unused = 0;
        // SAFETY: The caller guarantees that this is the field of the TSS. It needs no
        // alignment in this write.
        unsafe { entry_stack.write_unaligned(NO_STACK) };
        // SAFETY: As the caller guarantees, except for the place of the stack pointer. So
        // the CPU finds no stack for the next exception. That is a double fault, whose
        // handler never returns, so nothing gets back here with a wrong stack.
        unsafe { enter(frame, &raw mut unused) };
    }

    // SAFETY: `enter_without_stack` calls `enter`, and never returns.
    let exit = unsafe { run_through(enter_without_stack, context, space) };
    panic!("the program ended with {exit:?}, without a stack in the TSS");
}

#[cfg(test)]
mod tests {
    use super::*;

    const CODE: u64 = 0x40_0000;
    const STACK: u64 = 0x7fff_ffff_f000;

    fn with_rip(rip: u64) -> UserContext {
        UserContext::new(rip, STACK)
    }

    fn with_flags(rflags: u64) -> UserContext {
        UserContext {
            rflags,
            ..with_rip(CODE)
        }
    }

    fn frame(vector: u64, error_code: u64) -> Frame {
        Frame {
            vector,
            error_code,
            ..with_rip(CODE).to_frame()
        }
    }

    #[test]
    fn a_new_program_has_no_values_in_its_registers() {
        let context = with_rip(CODE);
        let registers = context.registers;
        let values = [
            registers.rax,
            registers.rbx,
            registers.rcx,
            registers.rdx,
            registers.rsi,
            registers.rdi,
            registers.rbp,
            registers.r8,
            registers.r9,
            registers.r10,
            registers.r11,
            registers.r12,
            registers.r13,
            registers.r14,
            registers.r15,
        ];
        assert_eq!(values, [0; 15]);
        assert_eq!(size_of_val(&values), size_of::<Registers>());
        assert_eq!((context.rip, context.rsp), (CODE, STACK));
        assert_eq!(context.rflags, 0x2);
        assert_eq!(context.check(), Ok(()));
    }

    #[test]
    fn only_an_instruction_pointer_in_the_range_for_programs_is_allowed() {
        for rip in [0x1_0000, CODE, 0x7fff_ffff_efff] {
            assert_eq!(with_rip(rip).check(), Ok(()), "{rip:#x}");
        }
        let refused = [
            0,
            0xffff,
            0x7fff_ffff_f000,
            // `iretq` with one of these three faults in the kernel.
            0x8000_0000_0000,
            0x5555_5555_5555_5555,
            0xffff_7fff_ffff_ffff,
            // The kernel.
            0xffff_8000_0000_0000,
            0xffff_ffff_8000_0000,
            u64::MAX,
        ];
        for rip in refused {
            let error = ContextError::InstructionPointer;
            assert_eq!(with_rip(rip).check(), Err(error), "{rip:#x}");
        }
    }

    #[test]
    fn only_flags_that_a_program_can_set_are_allowed() {
        let allowed: Vec<u32> = (0..64)
            .filter(|bit| with_flags(1 << bit).check().is_ok())
            .collect();
        assert_eq!(allowed, [0, 1, 2, 4, 6, 7, 8, 10, 11, 14, 16, 18, 21]);
        // All of them together, and one more.
        assert_eq!(with_flags(0x25_4dd7).check(), Ok(()));
        assert_eq!(with_flags(0x25_4fd7).check(), Err(ContextError::Flags));
        assert_eq!(with_flags(u64::MAX).check(), Err(ContextError::Flags));
    }

    #[test]
    fn a_program_can_have_any_stack_pointer() {
        for rsp in [0, 0x5555_5555_5555_5555, 0xffff_ffff_8000_0000, u64::MAX] {
            assert_eq!(UserContext::new(CODE, rsp).check(), Ok(()));
        }
    }

    #[test]
    fn a_program_runs_in_ring_3_with_its_own_registers() {
        let mut context = with_flags(0x25_4dd7);
        context.registers.rax = 0x1111;
        context.registers.r15 = 0xffff;
        let frame = context.to_frame();
        assert!(frame.from_user_mode());
        assert_eq!((frame.cs, frame.ss), (0x23, 0x1b));
        assert_eq!((frame.registers.rax, frame.registers.r15), (0x1111, 0xffff));
        assert_eq!((frame.rip, frame.rsp), (CODE, STACK));
        // With the interrupt flag, which is not a part of the context.
        assert_eq!(frame.rflags, 0x25_4fd7);
        assert_eq!(UserContext::from_frame(&frame), context);
    }

    #[test]
    fn an_exception_has_an_error_code_and_an_address_only_if_there_is_one() {
        let page_fault = Exception::new(&frame(14, 0x7), 0x1234);
        assert_eq!(page_fault.error_code, Some(0x7));
        assert_eq!(page_fault.address, Some(0x1234));
        assert_eq!(
            page_fault.to_string(),
            "page fault (vector 14), error code 0x7, address 0x0000000000001234"
        );
        let protection = Exception::new(&frame(13, 0), 0x1234);
        assert_eq!(
            protection.to_string(),
            "general protection fault (vector 13), error code 0x0"
        );
        let breakpoint = Exception::new(&frame(3, 0), 0x1234);
        assert_eq!((breakpoint.error_code, breakpoint.address), (None, None));
        assert_eq!(breakpoint.to_string(), "breakpoint (vector 3)");
    }

    #[test]
    fn only_vector_0x80_is_a_system_call() {
        assert_eq!(Exit::new(&frame(0x80, 0), 0x1234), Exit::SystemCall);
        for vector in 0..32 {
            let frame = frame(vector, 0);
            let exception = Exit::Exception(Exception::new(&frame, 0x1234));
            assert_eq!(Exit::new(&frame, 0x1234), exception);
        }
    }
}
