//! Functions that cause CPU exceptions on purpose, for the test kernels.
//!
//! Only the test kernels enable the `exception-tests` feature that builds
//! this module.
//!
//! Each function first loads every general-purpose register except RSP with
//! its value from [`PATTERNS`], then runs the instruction that causes the
//! exception. The instruction itself changes no register. So the exception
//! report must show exactly these values, and a test can check that the
//! entry stubs saved each register in its right place.
//! [`breakpoint_with_flags`] does the same with two flags instead of the
//! registers.
//!
//! Call [`idt::init`](super::idt::init) first. Without Ferux's IDT, the CPU
//! finds no handler for the exception and resets.

use core::arch::asm;

use super::idt::Registers;

/// The value of each register when the exception happens: the register's
/// number, 1 to 15, in every hex digit.
pub const PATTERNS: Registers = Registers {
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
};

/// The address that [`page_fault`] reads. It is the value of R15, the last
/// byte of the address space, which Ferux never maps.
pub const PAGE_FAULT_ADDRESS: u64 = PATTERNS.r15;

/// The RFLAGS bit of the direction flag, which makes string instructions run
/// from high addresses to low ones.
pub const DIRECTION_FLAG: u64 = 1 << 10;

/// The RFLAGS bit of the alignment check flag. In ring 0, it does not check any
/// alignment, but it turns off the protection of user memory from the kernel
/// (SMAP), if the CPU has it.
pub const ALIGNMENT_CHECK_FLAG: u64 = 1 << 18;

/// A zero in memory, for the divisor of [`divide_error`].
static ZERO: u64 = 0;

/// Runs `asm!` with the `before` lines, then the lines that load
/// [`PATTERNS`], then the `after` lines. The lines can use each pattern as
/// the operand `{<register>_pattern}`, for example `{rax_pattern}`.
macro_rules! asm_with_patterns {
    ([$($before:literal),*], [$($after:literal),+ $(,)?], $($operands:tt)*) => {
        asm!(
            $($before,)*
            "movabs rax, {rax_pattern}",
            "movabs rbx, {rbx_pattern}",
            "movabs rcx, {rcx_pattern}",
            "movabs rdx, {rdx_pattern}",
            "movabs rsi, {rsi_pattern}",
            "movabs rdi, {rdi_pattern}",
            "movabs rbp, {rbp_pattern}",
            "movabs r8, {r8_pattern}",
            "movabs r9, {r9_pattern}",
            "movabs r10, {r10_pattern}",
            "movabs r11, {r11_pattern}",
            "movabs r12, {r12_pattern}",
            "movabs r13, {r13_pattern}",
            "movabs r14, {r14_pattern}",
            "movabs r15, {r15_pattern}",
            $($after),+,
            rax_pattern = const PATTERNS.rax,
            rbx_pattern = const PATTERNS.rbx,
            rcx_pattern = const PATTERNS.rcx,
            rdx_pattern = const PATTERNS.rdx,
            rsi_pattern = const PATTERNS.rsi,
            rdi_pattern = const PATTERNS.rdi,
            rbp_pattern = const PATTERNS.rbp,
            r8_pattern = const PATTERNS.r8,
            r9_pattern = const PATTERNS.r9,
            r10_pattern = const PATTERNS.r10,
            r11_pattern = const PATTERNS.r11,
            r12_pattern = const PATTERNS.r12,
            r13_pattern = const PATTERNS.r13,
            r14_pattern = const PATTERNS.r14,
            r15_pattern = const PATTERNS.r15,
            $($operands)*
        )
    };
}

/// Runs `int3` with every register set to its pattern. The breakpoint
/// handler runs and returns.
///
/// Returns whether every register still had its pattern after the handler
/// returned.
pub fn breakpoint() -> bool {
    let difference: u64;
    // SAFETY: The block saves RBX and RBP, which it may not name as
    // operands, on the stack and restores them at the end. It declares every
    // other register it changes as an output. `int3` runs the breakpoint
    // handler, which returns to the next instruction with every register
    // restored. The pushes and pops are balanced, so RSP ends as it started.
    unsafe {
        asm_with_patterns!(
            ["push rbx", "push rbp"],
            [
                "int3",
                // XOR each register with its pattern. The result is 0 if the
                // register still holds it. RAX is the scratch register, so
                // its own value waits on the stack.
                "push rax",
                "movabs rax, {rbx_pattern}",
                "xor rbx, rax",
                "movabs rax, {rcx_pattern}",
                "xor rcx, rax",
                "movabs rax, {rdx_pattern}",
                "xor rdx, rax",
                "movabs rax, {rsi_pattern}",
                "xor rsi, rax",
                "movabs rax, {rdi_pattern}",
                "xor rdi, rax",
                "movabs rax, {rbp_pattern}",
                "xor rbp, rax",
                "movabs rax, {r8_pattern}",
                "xor r8, rax",
                "movabs rax, {r9_pattern}",
                "xor r9, rax",
                "movabs rax, {r10_pattern}",
                "xor r10, rax",
                "movabs rax, {r11_pattern}",
                "xor r11, rax",
                "movabs rax, {r12_pattern}",
                "xor r12, rax",
                "movabs rax, {r13_pattern}",
                "xor r13, rax",
                "movabs rax, {r14_pattern}",
                "xor r14, rax",
                "movabs rax, {r15_pattern}",
                "xor r15, rax",
                // Collect every difference in RBX.
                "or rbx, rcx",
                "or rbx, rdx",
                "or rbx, rsi",
                "or rbx, rdi",
                "or rbx, rbp",
                "or rbx, r8",
                "or rbx, r9",
                "or rbx, r10",
                "or rbx, r11",
                "or rbx, r12",
                "or rbx, r13",
                "or rbx, r14",
                "or rbx, r15",
                // Then the difference of RAX, and the result goes to RAX.
                "pop rax",
                "movabs rcx, {rax_pattern}",
                "xor rax, rcx",
                "or rax, rbx",
                "pop rbp",
                "pop rbx",
            ],
            out("rax") difference,
            out("rcx") _,
            out("rdx") _,
            out("rsi") _,
            out("rdi") _,
            out("r8") _,
            out("r9") _,
            out("r10") _,
            out("r11") _,
            out("r12") _,
            out("r13") _,
            out("r14") _,
            out("r15") _,
        );
    }
    difference == 0
}

/// Returns the flags register (RFLAGS). In a breakpoint function, these are the
/// flags of the handler, and not those of the interrupted code.
pub fn flags() -> u64 {
    let flags: u64;
    // SAFETY: `pushfq` pushes RFLAGS on the stack and `pop` takes it off
    // again into a register. The stack ends as it started, and no flag changes.
    unsafe { asm!("pushfq", "pop {}", out(reg) flags, options(nomem, preserves_flags)) };
    flags
}

/// Runs `int3` with [`DIRECTION_FLAG`] and [`ALIGNMENT_CHECK_FLAG`] set. The
/// breakpoint handler runs and returns.
///
/// Returns the flags register right after the handler returned. Then both flags
/// get the values that they had before.
pub fn breakpoint_with_flags() -> u64 {
    let after: u64;
    // SAFETY: The first `pushfq` keeps the flags on the stack, and the last
    // `popfq` restores them, so the direction flag is clear at the end, as Rust
    // code expects. In between, only the instructions of this block run with the
    // two flags set, and none of them is a string instruction: the entry routine
    // loads its own flags before it calls Rust code. In ring 0, the alignment
    // check flag causes no exception. `int3` runs the breakpoint handler, which
    // returns to the next instruction with every register restored. The pushes and
    // pops are balanced, so RSP ends as it started.
    unsafe {
        asm!(
            "pushfq",
            "pushfq",
            "or qword ptr [rsp], {flags}",
            "popfq",
            "int3",
            "pushfq",
            "pop {after}",
            "popfq",
            flags = const DIRECTION_FLAG | ALIGNMENT_CHECK_FLAG,
            after = out(reg) after,
        );
    }
    after
}

/// Divides by a zero in memory, which causes a divide error.
pub fn divide_error() -> ! {
    // SAFETY: `div` faults before it changes any register, and the handler
    // of a divide error reports it and halts the CPU core, so the code never
    // continues. `ud2` makes sure of that even if `div` did not fault. The
    // block never returns, so it may change every register.
    unsafe {
        asm_with_patterns!(
            [],
            ["div qword ptr [rip + {zero}]", "ud2"],
            zero = sym ZERO,
            options(noreturn),
        )
    }
}

/// Runs `ud2`, which causes an invalid opcode exception.
pub fn invalid_opcode() -> ! {
    // SAFETY: The handler of an invalid opcode exception reports it and
    // halts the CPU core, so the code never continues. The block never
    // returns, so it may change every register.
    unsafe { asm_with_patterns!([], ["ud2"], options(noreturn)) }
}

/// Reads memory at the address in RSI, which is not canonical, so the CPU
/// raises a general protection fault.
pub fn general_protection_fault() -> ! {
    // SAFETY: RSI holds 0x5555555555555555. Bits 63 to 47 of that address
    // are not all equal, so it is not canonical, and the read faults before
    // it reaches memory. The handler of a general protection fault reports it
    // and halts the CPU core, so the code never continues. `ud2` makes sure
    // of that even if the read did not fault. The block never returns, so it
    // may change every register.
    unsafe { asm_with_patterns!([], ["cmp byte ptr [rsi], 0", "ud2"], options(noreturn)) }
}

/// Sleeps for good with a stack pointer that points to no memory: RSP holds
/// the pattern of RBP. An exception that arrives from outside, such as a
/// machine check, can only be reported if its handler runs on its own stack.
///
/// Call it with interrupts off. Normal interrupts have no stack of their own.
pub fn sleep_without_a_stack() -> ! {
    // SAFETY: The block never uses the stack, never returns, and accesses no
    // memory, so it may change every register, also RSP. If an exception
    // arrives, its handler either has its own stack, or the CPU cannot save
    // the state at the address in RSP, which is not canonical, and raises a
    // double fault, whose handler has its own stack. Both report the
    // exception and halt the CPU core.
    unsafe { asm_with_patterns!([], ["mov rsp, rbp", "2: hlt", "jmp 2b"], options(noreturn)) }
}

/// Runs the handler of a non-maskable interrupt with `int 2`, while the stack
/// pointer points to no memory: RSP holds the pattern of RBP. The report can
/// only appear if the handler runs on its own stack.
///
/// The CPU handles `int 2` like a real non-maskable interrupt, except that it
/// does not hold back further ones. Neither has an error code. Call it with
/// interrupts off. Normal interrupts have no stack of their own.
pub fn non_maskable_interrupt() -> ! {
    // SAFETY: The handler of a non-maskable interrupt runs on its own stack,
    // reports the interrupt and halts the CPU core, so the code never
    // continues. If it had no stack of its own, the CPU could not save the
    // state at the address in RSP, which is not canonical, and would raise a
    // double fault, whose handler has its own stack and also halts. The
    // block does not use the stack itself and never returns, so it may
    // change every register, also RSP.
    unsafe { asm_with_patterns!([], ["mov rsp, rbp", "int 2", "ud2"], options(noreturn)) }
}

/// Reads the byte at `address`, which must not be mapped, so the CPU raises
/// a page fault with `address` in CR2. The registers do not get patterns.
pub fn read_unmapped(address: u64) -> ! {
    // SAFETY: The read only loads one byte into AL, which the block never
    // returns from. If the page is not mapped, it faults before it reaches
    // memory, and the handler reports the page fault and halts the CPU core.
    // If the page is mapped after all, `ud2` stops the code instead, so the
    // value read is never used. The test kernels only pass addresses of
    // memory that was unmapped before, not of device registers, where a read
    // could change something. The block never returns, so it may change every
    // register.
    unsafe {
        asm!(
            "mov al, byte ptr [{address}]",
            "ud2",
            address = in(reg) address,
            options(noreturn, nostack),
        )
    }
}

/// Reads the byte at [`PAGE_FAULT_ADDRESS`], which is not mapped, so the
/// CPU raises a page fault.
pub fn page_fault() -> ! {
    // SAFETY: R15 holds `PAGE_FAULT_ADDRESS`. Neither Limine nor Ferux maps
    // that page, so the read faults before it reaches memory, and the
    // `page_fault` test kernel checks that. The handler of a page fault
    // reports it and halts the CPU core, so the code never continues. `ud2`
    // makes sure of that even if the read did not fault. The block never
    // returns, so it may change every register.
    unsafe { asm_with_patterns!([], ["cmp byte ptr [r15], 0", "ud2"], options(noreturn)) }
}
