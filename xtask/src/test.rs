//! `cargo xtask test`: boots the kernel and the test kernels in QEMU and
//! checks what they do.
//!
//! Each test case boots one kernel without a display and reads the serial
//! port from QEMU's standard output. A case passes when:
//!
//! - [`Expect::Output`]: the serial output contains every expected text, in
//!   the given order, and none of the forbidden ones. These kernels halt or
//!   wait for interrupts at the end, so the runner stops QEMU once the
//!   expected texts are there. If QEMU exits by itself, for example because
//!   the CPU reset, the case fails.
//! - [`Expect::Exit`]: QEMU exits with the expected status. Test kernels end
//!   QEMU through the `isa-debug-exit` device.
//!
//! The test kernels are the files in `kernel/tests/`.
//!
//! A case can also press keys or raise a machine check, through QEMU's monitor
//! (see [`Setup::Monitor`]).
//!
//! `cargo xtask check-image` uses the same runner to boot an ISO image, once
//! from a CD and once from a USB drive, and check it like the `boot` case.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use crate::modules::Module;
use crate::qemu::{self, Drive};
use crate::{Layout, cargo, io_error, make_boot_dir, modules, requests};

/// How long one test case may run. The boot takes a few seconds, so this
/// leaves room for slow machines without hardware acceleration.
const TIMEOUT: Duration = Duration::from_secs(120);

/// The QEMU exit status when a test kernel reports success, as defined by
/// `ferux_core::qemu::Outcome::Success`.
const EXIT_SUCCESS: i32 = 33;

/// The QEMU exit status when a test kernel reports a failure, as defined by
/// `ferux_core::qemu::Outcome::Failure`.
const EXIT_FAILURE: i32 = 35;

/// The QEMU options that every test case adds: no window, and the
/// `isa-debug-exit` device at I/O port `0xF4`.
const QEMU_TEST_ARGS: &[&str] = &[
    "-display",
    "none",
    "-device",
    "isa-debug-exit,iobase=0xf4,iosize=0x01",
];

/// The copy of an ISO image that boots from a USB drive, relative to the
/// target directory.
const USB_IMAGE: &str = "image-usb.iso";

/// The name in the boot entry for CDs, and where it is in an ISO image. The
/// entry must be in sector 17, and a CD sector has 2048 bytes.
const CD_ENTRY_NAME: &[u8] = b"EL TORITO SPECIFICATION";
const CD_ENTRY_NAME_START: usize = 17 * 2048 + 7;

/// The kernel that a test case boots.
#[derive(Clone, Copy, Debug)]
enum Kernel {
    /// The Ferux kernel itself.
    Main,
    /// A test kernel from `kernel/tests/<name>.rs`.
    Test(&'static str),
}

/// What a test case expects.
#[derive(Clone, Copy, Debug)]
enum Expect {
    /// The serial output contains every text of `texts`, each one after the
    /// end of the one before it, and none of `forbidden`. QEMU does not exit
    /// by itself.
    Output {
        texts: &'static [&'static str],
        forbidden: &'static [&'static str],
    },
    /// QEMU exits with this status.
    Exit(i32),
}

/// How a test case differs from a plain boot.
#[derive(Clone, Copy, Debug)]
enum Setup {
    /// Nothing is different.
    Plain,
    /// More options for QEMU.
    QemuArgs(&'static [&'static str]),
    /// Once the serial output contains `after`, the runner sends `commands`
    /// to the QEMU monitor, one after the other. For example, `sendkey`
    /// presses and releases a key, given as key names joined by `-`.
    Monitor {
        after: &'static str,
        commands: &'static [&'static str],
    },
    /// Files that Limine loads next to the kernel.
    Modules(&'static [Module]),
}

/// One test case.
struct Case {
    name: &'static str,
    kernel: Kernel,
    setup: Setup,
    expect: Expect,
}

/// The modules of the `modules` test kernel, which has the same list.
const TEST_MODULES: &[Module] = &[
    Module {
        name: "empty",
        contents: Vec::new,
    },
    Module {
        name: "short.txt",
        contents: || b"A file that Limine loaded.\n".to_vec(),
    },
    // Three pages and a part of a fourth one.
    Module {
        name: "pages",
        contents: || pattern(3 * 4096 + 5),
    },
    // Has at least one page of 2 MiB, wherever Limine puts it.
    Module {
        name: "large",
        contents: || pattern(4 * 1024 * 1024 + 1),
    },
];

/// Returns `length` bytes that look random, so a byte from the wrong place is
/// noticed. `kernel/tests/modules.rs` has the same function.
fn pattern(length: u32) -> Vec<u8> {
    (0..length)
        .map(|at| (at.wrapping_mul(0x9e37_79b1) >> 24) as u8)
        .collect()
}

/// What the Ferux kernel must print when it boots.
const BOOT: Expect = Expect::Output {
    texts: &[
        "[INFO ] Ferux ",
        "[INFO ] GDT and TSS loaded",
        "[INFO ] IDT loaded",
        "[INFO ] Stack guard pages unmapped",
        "[INFO ] Screen: ",
        "[INFO ] Bootloader: Limine ",
        "[INFO ] Memory map: ",
        "[INFO ] Frame allocator: ",
        "[INFO ] Page tables: Ferux's own, ",
        "[INFO ] CPU protections: SMEP ",
        "[INFO ] Bootloader memory: ",
        "[INFO ] Timer: PIT at 99.998 Hz (100 Hz requested)",
        "[INFO ] Interrupts enabled",
        "[INFO ] Threads: started, the boot goes on in thread 0 \"main\"\n",
        "[INFO ] Keyboard: PS/2, US layout",
        "[INFO ] Nothing more to do yet. Waiting for interrupts.",
    ],
    // Without its setup, the frame allocator has no free memory.
    forbidden: &[
        "[ERROR]",
        "[WARN ]",
        "KERNEL PANIC",
        "Frame allocator: 0 MiB",
        "Bootloader memory: 0 MiB",
    ],
};

/// What a test kernel must print when a CPU exception stops it: the first
/// line of the report after `CPU exception: `, any `more` texts, the kernel
/// selectors, and every register with the value that
/// `ferux_core::cpu::trigger::PATTERNS` gave it.
macro_rules! exception_report {
    ($first:literal, [$($more:literal),*], forbidden: $forbidden:expr) => {
        Expect::Output {
            texts: &[
                concat!("KERNEL PANIC: CPU exception: ", $first, "\n"),
                $($more,)*
                " CS=0x0000000000000008 RFLAGS=0x",
                " SS=0x0000000000000010\n",
                "  RAX=0x1111111111111111 RBX=0x2222222222222222 RCX=0x3333333333333333\n",
                "  RDX=0x4444444444444444 RSI=0x5555555555555555 RDI=0x6666666666666666\n",
                "  RBP=0x7777777777777777 R8 =0x8888888888888888 R9 =0x9999999999999999\n",
                "  R10=0xaaaaaaaaaaaaaaaa R11=0xbbbbbbbbbbbbbbbb R12=0xcccccccccccccccc\n",
                "  R13=0xdddddddddddddddd R14=0xeeeeeeeeeeeeeeee R15=0xffffffffffffffff\n",
                "  at ",
                "idt.rs:",
            ],
            forbidden: $forbidden,
        }
    };
}

/// What a test kernel must print when it overflows the kernel stack: a double
/// fault report that names the overflow, with CR2 in the guard page.
const STACK_OVERFLOW: Expect = Expect::Output {
    texts: &[
        concat!(
            "KERNEL PANIC: CPU exception: double fault (vector 8), error code 0x0\n",
            "  kernel stack overflow: CR2 is in the guard page\n",
            "  CR2=0x",
        ),
        "  at ",
        "idt.rs:",
    ],
    forbidden: &[],
};

const CASES: &[Case] = &[
    Case {
        name: "boot",
        kernel: Kernel::Main,
        setup: Setup::Plain,
        expect: BOOT,
    },
    // A CPU with every feature that QEMU has, such as 5-level paging and
    // protections for kernel mode that the default CPU does not have.
    Case {
        name: "boot_cpu_max",
        kernel: Kernel::Main,
        setup: Setup::QemuArgs(&["-cpu", "max"]),
        expect: BOOT,
    },
    // This CPU says that it is from Intel, and does not say that it is safe from Meltdown.
    Case {
        name: "boot_cpu_intel",
        kernel: Kernel::Main,
        setup: Setup::QemuArgs(&["-cpu", "max,vendor=GenuineIntel"]),
        expect: Expect::Output {
            texts: &[
                "[INFO ] CPU protections: SMEP on, SMAP on, UMIP on\n",
                "[WARN ] This CPU may be open to the Meltdown attack. ",
                "[INFO ] Nothing more to do yet. Waiting for interrupts.",
            ],
            forbidden: &["[ERROR]", "KERNEL PANIC"],
        },
    },
    Case {
        name: "panic",
        kernel: Kernel::Test("panic"),
        setup: Setup::Plain,
        expect: Expect::Output {
            texts: &["KERNEL PANIC: test panic 42\n", "  at ", "panic.rs:"],
            // This kernel does not start threads.
            forbidden: &["  in thread "],
        },
    },
    Case {
        name: "panic_serial_lock",
        kernel: Kernel::Test("panic_serial_lock"),
        setup: Setup::Plain,
        expect: Expect::Output {
            texts: &[
                "KERNEL PANIC: panic while the serial lock is held\n",
                "  at ",
                "panic_serial_lock.rs:",
            ],
            forbidden: &[],
        },
    },
    Case {
        name: "panic_console_lock",
        kernel: Kernel::Test("panic_console_lock"),
        setup: Setup::Plain,
        expect: Expect::Output {
            texts: &[
                "[INFO ] shown on serial\n",
                "KERNEL PANIC: panic while the console lock is held\n",
                "  at ",
                "panic_console_lock.rs:",
                // Sent after the report on the screen.
                "the report is finished\n",
            ],
            forbidden: &[],
        },
    },
    Case {
        name: "panic_message_guard",
        kernel: Kernel::Test("panic_message_guard"),
        setup: Setup::Plain,
        expect: Expect::Output {
            texts: &[
                "KERNEL PANIC: value 2, interrupts on: false\n",
                "  at ",
                "panic_message_guard.rs:",
                // On the serial port and on the screen.
                "the message was shown 2 times\n",
            ],
            forbidden: &[],
        },
    },
    Case {
        name: "boot_info",
        kernel: Kernel::Test("boot_info"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "gdt",
        kernel: Kernel::Test("gdt"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "breakpoint",
        kernel: Kernel::Test("breakpoint"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "divide_error",
        kernel: Kernel::Test("divide_error"),
        setup: Setup::Plain,
        expect: exception_report!("divide error (vector 0)", [], forbidden: &["CR2="]),
    },
    Case {
        name: "invalid_opcode",
        kernel: Kernel::Test("invalid_opcode"),
        setup: Setup::Plain,
        expect: exception_report!("invalid opcode (vector 6)", [], forbidden: &["CR2="]),
    },
    Case {
        name: "general_protection_fault",
        kernel: Kernel::Test("general_protection_fault"),
        setup: Setup::Plain,
        expect: exception_report!(
            "general protection fault (vector 13), error code 0x0",
            [],
            forbidden: &["CR2="]
        ),
    },
    Case {
        name: "page_fault",
        kernel: Kernel::Test("page_fault"),
        setup: Setup::Plain,
        expect: exception_report!(
            "page fault (vector 14), error code 0x0",
            ["  CR2=0xffffffffffffffff\n"],
            forbidden: &[]
        ),
    },
    Case {
        name: "machine_check",
        kernel: Kernel::Test("machine_check"),
        setup: Setup::Monitor {
            after: "READY\n",
            // CPU 0, bank 0, then the status: valid, not corrected, enabled,
            // and the state of the CPU may be wrong (bits 63, 61, 60 and 57).
            // Then the global status: a machine check is in progress (bit 2).
            // Then the address and the extra information, not used here.
            commands: &["mce 0 0 0xb200000000000000 0x4 0 0"],
        },
        expect: Expect::Output {
            texts: &[
                "KERNEL PANIC: CPU exception: machine check (vector 18)\n",
                " CS=0x0000000000000008 RFLAGS=0x",
                // Only a handler on its own stack can run with this one.
                "  RSP=0x7777777777777777 SS=0x0000000000000010\n",
                "  RAX=0x1111111111111111 RBX=0x2222222222222222 RCX=0x3333333333333333\n",
                "  at ",
                "idt.rs:",
            ],
            forbidden: &["CR2="],
        },
    },
    Case {
        name: "non_maskable_interrupt",
        kernel: Kernel::Test("non_maskable_interrupt"),
        setup: Setup::Plain,
        expect: Expect::Output {
            texts: &[
                "KERNEL PANIC: CPU exception: non-maskable interrupt (vector 2)\n",
                " CS=0x0000000000000008 RFLAGS=0x",
                // Only a handler on its own stack can run with this one.
                "  RSP=0x7777777777777777 SS=0x0000000000000010\n",
                "  RAX=0x1111111111111111 RBX=0x2222222222222222 RCX=0x3333333333333333\n",
                "  at ",
                "idt.rs:",
            ],
            forbidden: &["CR2="],
        },
    },
    Case {
        name: "foreign_request",
        kernel: Kernel::Test("foreign_request"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "device_page",
        kernel: Kernel::Test("device_page"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "guard_page",
        kernel: Kernel::Test("guard_page"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "frames",
        kernel: Kernel::Test("frames"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    // The panic at the end shows that a report still works. If a check fails,
    // the kernel ends QEMU instead.
    Case {
        name: "reclaim_memory",
        kernel: Kernel::Test("reclaim_memory"),
        setup: Setup::Plain,
        expect: Expect::Output {
            texts: &[
                "[INFO ] all checks passed\n",
                "KERNEL PANIC: panic after the memory was reused\n",
                "  at ",
                "reclaim_memory.rs:",
            ],
            forbidden: &["[ERROR]"],
        },
    },
    Case {
        name: "address_space",
        kernel: Kernel::Test("address_space"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "pages",
        kernel: Kernel::Test("pages"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "user_space",
        kernel: Kernel::Test("user_space"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "user_copy",
        kernel: Kernel::Test("user_copy"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "user_space_in_use",
        kernel: Kernel::Test("user_space_in_use"),
        setup: Setup::Plain,
        expect: Expect::Output {
            texts: &[
                "[INFO ] an address space may be dropped after the CPU used it\n",
                "KERNEL PANIC: the address space of a program was dropped while the CPU used it\n",
                "  at ",
                "user_space.rs:",
            ],
            forbidden: &[],
        },
    },
    Case {
        name: "user_mode",
        kernel: Kernel::Test("user_mode"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    // This CPU has AVX and other extensions, which must be off for programs. It says that
    // it is from Intel, the default one that it is from AMD. They differ in `sysenter`.
    Case {
        name: "user_mode_cpu_max",
        kernel: Kernel::Test("user_mode"),
        setup: Setup::QemuArgs(&["-cpu", "max,vendor=GenuineIntel"]),
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "user_mode_panic",
        kernel: Kernel::Test("user_mode_panic"),
        setup: Setup::Plain,
        expect: exception_report!(
            "page fault (vector 14), error code 0x0",
            ["  CR2=0xffffffffffffffff\n"],
            forbidden: &[]
        ),
    },
    Case {
        name: "user_mode_double_fault",
        kernel: Kernel::Test("user_mode_double_fault"),
        setup: Setup::Plain,
        expect: Expect::Output {
            texts: &[
                "KERNEL PANIC: CPU exception: double fault (vector 8), error code 0x0\n",
                // The segments and the stack pointer of the program.
                " CS=0x0000000000000023 RFLAGS=0x",
                "  RSP=0x0000000000007000 SS=0x000000000000001b\n",
                "  RAX=0x1111111111111111 RBX=0x2222222222222222 RCX=0x3333333333333333\n",
                "  at ",
                "idt.rs:",
            ],
            forbidden: &[],
        },
    },
    Case {
        name: "user_mode_with_lock",
        kernel: Kernel::Test("user_mode_with_lock"),
        setup: Setup::Plain,
        expect: Expect::Output {
            texts: &[
                "[INFO ] a program may run after the lock was released\n",
                "KERNEL PANIC: a program must not run with a spin lock held, ",
                "  at ",
                "user_mode_with_lock.rs:",
            ],
            forbidden: &[],
        },
    },
    Case {
        name: "user_mode_preemption",
        kernel: Kernel::Test("user_mode_preemption"),
        setup: Setup::Monitor {
            after: "READY\n",
            commands: &["sendkey a"],
        },
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "user_mode_threads",
        kernel: Kernel::Test("user_mode_threads"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "system_calls",
        kernel: Kernel::Test("system_calls"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "program_calls",
        kernel: Kernel::Test("program_calls"),
        setup: Setup::Plain,
        expect: Expect::Output {
            texts: &[
                "[INFO ] Program in thread 0 \"main\": Hello from user mode\n",
                "[INFO ] Program in thread 0 \"main\": a second line\n",
                // The character that starts a command for a terminal is replaced.
                "[INFO ] Program in thread 0 \"main\": a\u{fffd}[2Jb\n",
                "All checks are done\n",
            ],
            forbidden: &["ERROR", "PANIC", "must not appear", "a\u{1b}[2Jb"],
        },
    },
    Case {
        name: "page_after_free",
        kernel: Kernel::Test("page_after_free"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "heap",
        kernel: Kernel::Test("heap"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "heap_out_of_memory",
        kernel: Kernel::Test("heap_out_of_memory"),
        setup: Setup::Plain,
        expect: Expect::Output {
            texts: &[
                "[INFO ] using up all memory\n",
                "KERNEL PANIC: memory allocation of 1024 bytes failed\n",
                "  at ",
            ],
            forbidden: &[],
        },
    },
    Case {
        name: "heap_interrupt",
        kernel: Kernel::Test("heap_interrupt"),
        setup: Setup::Plain,
        expect: Expect::Output {
            texts: &[
                "[INFO ] the heap works outside of a handler\n",
                "KERNEL PANIC: the heap was used in an interrupt handler\n",
                "  at ",
                "heap.rs:",
            ],
            forbidden: &[],
        },
    },
    Case {
        name: "write_code",
        kernel: Kernel::Test("write_code"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "write_constant",
        kernel: Kernel::Test("write_constant"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "write_constant_direct_map",
        kernel: Kernel::Test("write_constant_direct_map"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "modules",
        kernel: Kernel::Test("modules"),
        setup: Setup::Modules(TEST_MODULES),
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "write_module",
        kernel: Kernel::Test("write_module"),
        setup: Setup::Modules(TEST_MODULES),
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "run_data",
        kernel: Kernel::Test("run_data"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "run_direct_map",
        kernel: Kernel::Test("run_direct_map"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "target_refused",
        kernel: Kernel::Test("target_refused"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    // The default CPU of QEMU does not have the protections that these cases need.
    Case {
        name: "read_program_memory",
        kernel: Kernel::Test("read_program_memory"),
        setup: Setup::QemuArgs(&["-cpu", "max"]),
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "write_program_memory",
        kernel: Kernel::Test("write_program_memory"),
        setup: Setup::QemuArgs(&["-cpu", "max"]),
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "run_program_code",
        kernel: Kernel::Test("run_program_code"),
        setup: Setup::QemuArgs(&["-cpu", "max"]),
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "stack_overflow",
        kernel: Kernel::Test("stack_overflow"),
        setup: Setup::Plain,
        expect: STACK_OVERFLOW,
    },
    Case {
        name: "stack_probe",
        kernel: Kernel::Test("stack_probe"),
        setup: Setup::Plain,
        expect: STACK_OVERFLOW,
    },
    Case {
        name: "exception_stacks",
        kernel: Kernel::Test("exception_stacks"),
        setup: Setup::Monitor {
            after: "READY\n",
            // As in the `machine_check` case.
            commands: &["mce 0 0 0xb200000000000000 0x4 0 0"],
        },
        expect: Expect::Output {
            texts: &[
                "panic 0: CPU exception: machine check (vector 18)\n",
                concat!(
                    "panic 1: CPU exception: double fault (vector 8), error code 0x0\n",
                    "  machine check stack overflow: CR2 is in the guard page\n",
                ),
                "panic 2: CPU exception: non-maskable interrupt (vector 2)\n",
                concat!(
                    "panic 3: CPU exception: double fault (vector 8), error code 0x0\n",
                    "  non-maskable interrupt stack overflow: CR2 is in the guard page\n",
                ),
                concat!(
                    "KERNEL PANIC: CPU exception: double fault (vector 8), error code 0x0\n",
                    "  double fault stack overflow: CR2 is in the guard page\n",
                    "  CR2=0x",
                ),
                "  at ",
                "idt.rs:",
                // The stack overflows once more after this line. The CPU must
                // halt then, and not reset.
                "the report is finished\n",
            ],
            // Nor print a second report.
            forbidden: &["the report is finished\n\nKERNEL PANIC"],
        },
    },
    Case {
        name: "lock_interrupts",
        kernel: Kernel::Test("lock_interrupts"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "handler_lock",
        kernel: Kernel::Test("handler_lock"),
        setup: Setup::Plain,
        expect: Expect::Output {
            texts: &[
                "[INFO ] the interrupted code may hold a lock\n",
                "KERNEL PANIC: a handler returned without releasing a lock\n",
                "  at ",
                "interrupts.rs:",
            ],
            forbidden: &[],
        },
    },
    Case {
        name: "context_switch",
        kernel: Kernel::Test("context_switch"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "threads",
        kernel: Kernel::Test("threads"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "thread_ticks",
        kernel: Kernel::Test("thread_ticks"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "preemption",
        kernel: Kernel::Test("preemption"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "preemption_registers",
        kernel: Kernel::Test("preemption_registers"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "preemption_breakpoint",
        kernel: Kernel::Test("preemption_breakpoint"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "thread_log",
        kernel: Kernel::Test("thread_log"),
        setup: Setup::Plain,
        expect: Expect::Output {
            texts: &[
                concat!(
                    "[INFO ] thread 0, line 0\n",
                    "[INFO ] thread 1, line 0\n",
                    "[INFO ] thread 2, line 0\n",
                    "[INFO ] thread 0, line 1\n",
                    "[INFO ] thread 1, line 1\n",
                    "[INFO ] thread 2, line 1\n",
                    "[INFO ] thread 0, line 2\n",
                    "[INFO ] thread 1, line 2\n",
                    "[INFO ] thread 2, line 2\n",
                ),
                "[INFO ] all checks passed\n",
            ],
            forbidden: &["[ERROR]", "KERNEL PANIC"],
        },
    },
    Case {
        name: "thread_memory",
        kernel: Kernel::Test("thread_memory"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "wait_queue",
        kernel: Kernel::Test("wait_queue"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "join",
        kernel: Kernel::Test("join"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "join_itself",
        kernel: Kernel::Test("join_itself"),
        setup: Setup::Plain,
        expect: Expect::Output {
            texts: &[
                "[INFO ] a thread has its own handle\n",
                "KERNEL PANIC: a thread must not wait for its own end\n",
                "\n  in thread 2 \"circle\"\n",
            ],
            forbidden: &[],
        },
    },
    Case {
        name: "measurements",
        kernel: Kernel::Test("measurements"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "sleep",
        kernel: Kernel::Test("sleep"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "sleep_with_lock",
        kernel: Kernel::Test("sleep_with_lock"),
        setup: Setup::Plain,
        expect: Expect::Output {
            texts: &[
                "[INFO ] a thread may sleep after it released a lock\n",
                "KERNEL PANIC: a thread must not wait with a spin lock held, ",
                "  at ",
                "sleep_with_lock.rs:",
                "\n  in thread 2 \"careless\"\n",
            ],
            forbidden: &[],
        },
    },
    Case {
        name: "mutex",
        kernel: Kernel::Test("mutex"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "mutex_twice",
        kernel: Kernel::Test("mutex_twice"),
        setup: Setup::Plain,
        expect: Expect::Output {
            texts: &[
                "[INFO ] a thread may lock a mutex again after it unlocked it\n",
                "KERNEL PANIC: a thread locked a mutex that it holds already\n",
                "  at ",
                "mutex_twice.rs:",
                "\n  in thread 2 \"hasty\"\n",
            ],
            forbidden: &[],
        },
    },
    Case {
        name: "mutex_with_lock",
        kernel: Kernel::Test("mutex_with_lock"),
        setup: Setup::Plain,
        expect: Expect::Output {
            texts: &[
                "[INFO ] a thread may take a spin lock while it holds a mutex\n",
                "KERNEL PANIC: a mutex must not be locked with a spin lock held, ",
                "  at ",
                "mutex_with_lock.rs:",
                "\n  in thread 2 \"careless\"\n",
            ],
            forbidden: &[],
        },
    },
    Case {
        name: "mutex_in_handler",
        kernel: Kernel::Test("mutex_in_handler"),
        setup: Setup::Plain,
        expect: Expect::Output {
            texts: &[
                "[INFO ] a thread may try to lock a mutex\n",
                "KERNEL PANIC: a mutex must not be locked with a spin lock held, ",
                "or in a handler\n",
                "  at ",
                "mutex_in_handler.rs:",
                "\n  in thread 0 \"main\"\n",
            ],
            forbidden: &["[ERROR]"],
        },
    },
    Case {
        name: "mutex_message_guard",
        kernel: Kernel::Test("mutex_message_guard"),
        setup: Setup::Plain,
        expect: Expect::Output {
            texts: &[
                "KERNEL PANIC: value 1, the guard is dropped\n",
                "  at ",
                "mutex_message_guard.rs:",
                "\n  in thread 0 \"main\"\n",
                "the message was shown 2 times\n",
            ],
            forbidden: &["[ERROR]", "failed: "],
        },
    },
    Case {
        name: "stress",
        kernel: Kernel::Test("stress"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "wait_with_lock",
        kernel: Kernel::Test("wait_with_lock"),
        setup: Setup::Plain,
        expect: Expect::Output {
            texts: &[
                "[INFO ] a thread may wait after it released a lock\n",
                "KERNEL PANIC: a thread must not wait with a spin lock held, ",
                "  at ",
                "wait_with_lock.rs:",
                "\n  in thread 2 \"careless\"\n",
            ],
            forbidden: &[],
        },
    },
    Case {
        name: "yield_with_lock",
        kernel: Kernel::Test("yield_with_lock"),
        setup: Setup::Plain,
        expect: Expect::Output {
            texts: &[
                "[INFO ] a thread may yield after it released a lock\n",
                "KERNEL PANIC: a thread must not yield with a spin lock held, ",
                "  at ",
                "yield_with_lock.rs:",
                "\n  in thread 2 \"greedy\"\n",
            ],
            forbidden: &[],
        },
    },
    Case {
        name: "thread_end_with_lock",
        kernel: Kernel::Test("thread_end_with_lock"),
        setup: Setup::Plain,
        expect: Expect::Output {
            texts: &[
                "[INFO ] a thread may end after it released a lock\n",
                "KERNEL PANIC: a thread switch while a lock is held\n",
                "  at ",
                "interrupts.rs:",
                "\n  in thread 3 \"forgetful\"\n",
            ],
            forbidden: &[],
        },
    },
    Case {
        name: "thread_stack_overflow",
        kernel: Kernel::Test("thread_stack_overflow"),
        setup: Setup::Plain,
        expect: Expect::Output {
            texts: &[
                "[INFO ] the thread runs\n",
                concat!(
                    "KERNEL PANIC: CPU exception: double fault (vector 8), error code 0x0\n",
                    "  thread stack overflow: CR2 is in the guard page\n",
                    "  CR2=0xffffff",
                ),
                "  at ",
                "idt.rs:",
                "\n  in thread 3 \"deep\"\n",
            ],
            forbidden: &[],
        },
    },
    Case {
        name: "timer_ticks",
        kernel: Kernel::Test("timer_ticks"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "timer_log",
        kernel: Kernel::Test("timer_log"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "keyboard",
        kernel: Kernel::Test("keyboard"),
        // The kernel compares the keys with its own list, in the same order.
        setup: Setup::Monitor {
            after: "READY\n",
            commands: &[
                "sendkey a",
                "sendkey shift-a",
                "sendkey caps_lock",
                "sendkey b",
                "sendkey shift-b",
                "sendkey 1",
                "sendkey caps_lock",
                "sendkey c",
                "sendkey shift-1",
                "sendkey spc",
                "sendkey ret",
                "sendkey up",
                "sendkey f12",
                "sendkey ctrl-c",
                "sendkey kp_7",
                "sendkey num_lock",
                "sendkey kp_7",
            ],
        },
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "keyboard_log",
        kernel: Kernel::Main,
        setup: Setup::Monitor {
            after: "Waiting for interrupts.\n",
            commands: &["sendkey h", "sendkey shift-i", "sendkey f1"],
        },
        expect: Expect::Output {
            texts: &[
                "[INFO ] Key: 'h'\n",
                "[INFO ] Key: LeftShift\n[INFO ] Key: 'I'\n",
                "[INFO ] Key: F1\n",
            ],
            forbidden: &["[ERROR]", "[WARN ]", "KERNEL PANIC"],
        },
    },
    Case {
        name: "keyboard_missing",
        kernel: Kernel::Main,
        setup: Setup::QemuArgs(&["-machine", "i8042=off"]),
        expect: Expect::Output {
            texts: &[
                "[WARN ] No PS/2 keyboard: NoController\n",
                "[INFO ] Nothing more to do yet. Waiting for interrupts.",
            ],
            forbidden: &["[ERROR]", "KERNEL PANIC"],
        },
    },
    Case {
        name: "timer_missing",
        kernel: Kernel::Main,
        setup: Setup::QemuArgs(&["-machine", "pit=off"]),
        expect: Expect::Output {
            texts: &[
                "[INFO ] Interrupts enabled\n",
                "[WARN ] The timer gives no interrupts, so the keyboard is not started\n",
                "[INFO ] Nothing more to do yet. Waiting for interrupts.",
            ],
            forbidden: &["[ERROR]", "KERNEL PANIC", "Keyboard: PS/2"],
        },
    },
    // The runner checks itself: a kernel that reports success must give the
    // success status, and one that reports failure the failure status.
    Case {
        name: "runner_pass",
        kernel: Kernel::Test("runner_pass"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "runner_fail",
        kernel: Kernel::Test("runner_fail"),
        setup: Setup::Plain,
        expect: Expect::Exit(EXIT_FAILURE),
    },
];

/// Runs every test case, with the release builds of the kernels if `release`
/// is true. The kernel itself and the boot directory must already be built.
pub fn run(layout: &Layout, release: bool) -> Result<ExitCode, String> {
    let tests = build_test_kernels(layout, release)?;
    println!();
    println!("Running {} test cases in QEMU", CASES.len());
    run_cases(CASES, |case| {
        let kernel = match case.kernel {
            // Cargo builds the kernel again together with the test kernels,
            // with their features, and replaces `layout.kernel()`. The boot
            // directory still has the kernel without these features.
            Kernel::Main => layout.boot().join("boot").join("ferux"),
            Kernel::Test(name) => tests
                .get(name)
                .cloned()
                .ok_or_else(|| format!("Cargo did not report the test kernel `{name}`"))?,
        };
        // Only `foreign_request` has a request of its own, so the check of the
        // kernel file must refuse this kernel, and no other.
        match requests::check(&kernel) {
            Ok(()) if case.name == "foreign_request" => {
                return Err("the check of the kernel file missed a foreign request".to_string());
            }
            Err(error) if case.name != "foreign_request" => return Err(error),
            _ => {}
        }
        let boot_dir = format!("test-boot/{}", case.name);
        let modules = match case.setup {
            Setup::Modules(modules) => modules,
            _ => modules::KERNEL,
        };
        make_boot_dir(layout, &layout.target.join(&boot_dir), &kernel, modules)?;
        run_case(layout, case.setup, case.expect, &Drive::BootDir(&boot_dir))
    })
}

/// Runs each case of `cases` with `run_one` and prints the results. Returns a
/// failure if at least one case failed.
fn run_cases(
    cases: &[Case],
    run_one: impl Fn(&Case) -> Result<Run, String>,
) -> Result<ExitCode, String> {
    let mut failed = Vec::new();
    for case in cases {
        let started = Instant::now();
        let run = run_one(case)?;
        if !report(case.name, case.expect, &run, started) {
            failed.push(case.name);
        }
    }
    println!();
    if failed.is_empty() {
        println!("All {} test cases passed.", cases.len());
        Ok(ExitCode::SUCCESS)
    } else {
        println!(
            "{} of {} test cases failed: {}",
            failed.len(),
            cases.len(),
            failed.join(", ")
        );
        Ok(ExitCode::FAILURE)
    }
}

/// Boots the ISO image `image`, once from a CD and once from a USB drive, and
/// checks that the kernel boots as in the `boot` test case.
///
/// The USB drive holds a copy without the boot entry for CDs. UEFI firmware
/// starts Limine from a partition there, but OVMF also uses the entry for CDs
/// if it finds no GPT, the partition table. Without the copy, a missing
/// partition could go unnoticed.
pub fn check_image(layout: &Layout, image: &Path) -> Result<ExitCode, String> {
    if !image.is_file() {
        return Err(format!("the image {} does not exist", image.display()));
    }
    println!("Booting {} in QEMU", image.display());
    let started = Instant::now();
    let run = run_case(layout, Setup::Plain, BOOT, &Drive::Cdrom(image))?;
    let cd_passed = report("image_cd", BOOT, &run, started);

    let mut contents = fs::read(image).map_err(|e| io_error("read", image, &e))?;
    remove_cd_entry(&mut contents)?;
    let copy = layout.target.join(USB_IMAGE);
    fs::write(&copy, contents).map_err(|e| io_error("write", &copy, &e))?;
    let started = Instant::now();
    let run = run_case(layout, Setup::Plain, BOOT, &Drive::Usb(&copy))?;
    let usb_passed = report("image_usb", BOOT, &run, started);

    Ok(if cd_passed && usb_passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Removes the name of the boot entry for CDs from the ISO image `image`, so
/// firmware does not recognize the entry any more.
fn remove_cd_entry(image: &mut [u8]) -> Result<(), String> {
    image
        .get_mut(CD_ENTRY_NAME_START..CD_ENTRY_NAME_START + CD_ENTRY_NAME.len())
        .filter(|name| *name == CD_ENTRY_NAME)
        .ok_or("the image has no boot entry for CDs")?
        .fill(0);
    Ok(())
}

/// Prints the result of a test case that started at `started`. On a failure,
/// also prints the end of the output. Returns whether the case passed.
fn report(name: &str, expect: Expect, run: &Run, started: Instant) -> bool {
    let seconds = started.elapsed().as_secs_f32();
    match judge(expect, run) {
        Ok(()) => {
            println!("test {name} ... ok ({seconds:.1} s)");
            true
        }
        Err(reason) => {
            println!("test {name} ... FAILED ({seconds:.1} s): {reason}");
            print_tail("serial output", &run.serial);
            print_tail("QEMU messages", &run.stderr);
            false
        }
    }
}

/// Builds the test kernels, with `--release` if `release` is true, and
/// returns the path of each, by name.
fn build_test_kernels(layout: &Layout, release: bool) -> Result<HashMap<String, PathBuf>, String> {
    println!("Building the test kernels");
    let mut args = vec![
        "test",
        "--package",
        "kernel",
        "--no-run",
        "--message-format=json-render-diagnostics",
    ];
    if release {
        args.push("--release");
    }
    for case in CASES {
        if let Kernel::Test(name) = case.kernel {
            args.extend(["--test", name]);
        }
    }
    let output = cargo(layout, &args)
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("could not start `cargo test`: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "`cargo test` could not build the test kernels ({})",
            output.status
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout.lines().filter_map(test_executable).collect())
}

/// Reads one line of Cargo's JSON messages. Returns the target name and the
/// executable if the line reports a built test target.
fn test_executable(line: &str) -> Option<(String, PathBuf)> {
    if json_string(line, "reason")? != "compiler-artifact" {
        return None;
    }
    let target = &line[line.find("\"target\":{")?..];
    if !target.contains("\"kind\":[\"test\"]") {
        return None;
    }
    let name = json_string(target, "name")?;
    let executable = json_string(line, "executable")?;
    Some((name, PathBuf::from(executable)))
}

/// Returns the first string value of `"key":` in a line of JSON. Handles the
/// escapes that Cargo writes in names and paths.
fn json_string(json: &str, key: &str) -> Option<String> {
    let start = json.find(&format!("\"{key}\":\""))? + key.len() + 4;
    let mut value = String::new();
    let mut chars = json[start..].chars();
    loop {
        match chars.next()? {
            '"' => return Some(value),
            '\\' => match chars.next()? {
                'n' => value.push('\n'),
                't' => value.push('\t'),
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    value.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
                }
                other => value.push(other),
            },
            c => value.push(c),
        }
    }
}

/// What happened when a test case ran.
#[derive(Debug, Default)]
struct Run {
    /// The serial output.
    serial: String,
    /// QEMU's own messages.
    stderr: String,
    /// Whether QEMU exited by itself.
    exited: bool,
    /// QEMU's exit status, if QEMU exited by itself. On Unix, there is none
    /// if a signal ended QEMU.
    status: Option<i32>,
    /// Whether the runner stopped QEMU because the time ran out.
    timed_out: bool,
}

/// Boots `drive` in QEMU and collects what happened.
fn run_case(
    layout: &Layout,
    setup: Setup,
    expect: Expect,
    drive: &Drive<'_>,
) -> Result<Run, String> {
    let (mut command, _) = qemu::command(layout, drive)?;
    command.args(QEMU_TEST_ARGS);
    let mut commands_after = None;
    match setup {
        // The modules are in the boot directory.
        Setup::Plain | Setup::Modules(_) => {}
        Setup::QemuArgs(args) => {
            command.args(args);
        }
        Setup::Monitor { after, commands } => {
            let monitor = Monitor::listen()?;
            command.args(["-monitor", &monitor.qemu_address()?]);
            commands_after = Some((monitor, after, commands));
        }
    }
    watch(&mut command, commands_after, expect)
}

/// Starts QEMU with `command` and collects what happens. Sends the monitor
/// commands of `commands_after` once its text is there. Stops QEMU early once
/// the output that `expect` asks for is there.
fn watch(
    command: &mut Command,
    mut commands_after: Option<(Monitor, &'static str, &'static [&'static str])>,
    expect: Expect,
) -> Result<Run, String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| qemu::start_error(command, &e))?;

    let (sender, receiver) = mpsc::channel();
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let reader = thread::spawn(move || {
        let mut buffer = [0; 4096];
        while let Ok(count @ 1..) = stdout.read(&mut buffer) {
            if sender.send(buffer[..count].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let stderr_reader = thread::spawn(move || {
        let mut text = Vec::new();
        let _ = stderr.read_to_end(&mut text);
        text
    });

    let mut run = Run::default();
    let mut serial = Vec::new();
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(chunk) => serial.extend(chunk),
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {}
        }
        let text = String::from_utf8_lossy(&serial).replace("\r\n", "\n");
        if let Some((monitor, after, commands)) = &mut commands_after
            && text.contains(*after)
            && let Err(error) = monitor.send(std::mem::take(commands))
        {
            stop(&mut child)?;
            return Err(error);
        }
        if let Expect::Output { texts, .. } = expect
            && first_missing(texts, &text).is_none()
        {
            // The kernel halts or waits after its last line. Give it a moment
            // to write anything forbidden, such as the report of a fatal
            // interrupt, then stop QEMU. If the CPU reset instead, QEMU has
            // exited by itself, which the check below records.
            thread::sleep(Duration::from_millis(500));
            if child.try_wait().map_err(|e| e.to_string())?.is_none() {
                stop(&mut child)?;
                break;
            }
        }
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            run.exited = true;
            run.status = status.code();
            break;
        }
        if Instant::now() > deadline {
            run.timed_out = true;
            stop(&mut child)?;
            break;
        }
    }
    let _ = reader.join();
    serial.extend(receiver.try_iter().flatten());
    run.serial = String::from_utf8_lossy(&serial).replace("\r\n", "\n");
    run.stderr = String::from_utf8_lossy(&stderr_reader.join().unwrap_or_default()).into_owned();
    Ok(run)
}

/// The connection to the QEMU monitor, which takes commands as lines of text.
///
/// The runner listens on a free local TCP port and QEMU connects to it when
/// it starts, so no other program can take the port in between. This works
/// the same on Linux and Windows.
struct Monitor {
    listener: TcpListener,
    connection: Option<TcpStream>,
}

impl Monitor {
    fn listen() -> Result<Self, String> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .map_err(|e| format!("could not open a port for the QEMU monitor: {e}"))?;
        // QEMU connects before the kernel starts, so `send` never has to
        // wait for it. If QEMU did not connect, `accept` fails at once.
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        Ok(Self {
            listener,
            connection: None,
        })
    }

    /// The value of QEMU's `-monitor` option.
    fn qemu_address(&self) -> Result<String, String> {
        let address = self.listener.local_addr().map_err(|e| e.to_string())?;
        Ok(format!("tcp:{address}"))
    }

    /// Sends `commands` one after the other.
    fn send(&mut self, commands: &[&str]) -> Result<(), String> {
        if commands.is_empty() {
            return Ok(());
        }
        // The kernel can still have a few steps to do after it wrote the text
        // that the runner waited for.
        thread::sleep(Duration::from_millis(200));
        let lines: String = commands.iter().map(|c| format!("{c}\n")).collect();
        let (mut connection, _) = self
            .listener
            .accept()
            .map_err(|e| format!("QEMU did not connect its monitor: {e}"))?;
        // On Windows, the connection is non-blocking like the listener.
        connection
            .set_nonblocking(false)
            .and_then(|()| connection.write_all(lines.as_bytes()))
            .map_err(|e| format!("could not send commands to QEMU: {e}"))?;
        // Stays open until the case ends.
        self.connection = Some(connection);
        Ok(())
    }
}

/// Stops QEMU and waits until it has exited.
fn stop(child: &mut Child) -> Result<(), String> {
    child
        .kill()
        .and_then(|()| child.wait())
        .map(|_| ())
        .map_err(|e| format!("could not stop QEMU: {e}"))
}

/// Returns the first of `texts` that `serial` does not contain after the end
/// of the text before it.
fn first_missing(texts: &[&'static str], serial: &str) -> Option<&'static str> {
    let mut rest = serial;
    for &text in texts {
        match rest.split_once(text) {
            Some((_, after)) => rest = after,
            None => return Some(text),
        }
    }
    None
}

/// Checks a run against what its case expects.
fn judge(expect: Expect, run: &Run) -> Result<(), String> {
    let ending = if run.timed_out {
        format!("stopped after {} s", TIMEOUT.as_secs())
    } else if run.exited {
        match run.status {
            Some(status) => format!("QEMU exited with status {status}"),
            None => "QEMU exited without a status".to_string(),
        }
    } else {
        "QEMU was stopped".to_string()
    };
    match expect {
        Expect::Output { texts, forbidden } => {
            if let Some(text) = first_missing(texts, &run.serial) {
                let place = if run.serial.contains(text) {
                    " after the text before it"
                } else {
                    ""
                };
                let text = text.trim_end();
                return Err(format!("no `{text}` on serial{place} ({ending})"));
            }
            if let Some(text) = forbidden.iter().find(|t| run.serial.contains(*t)) {
                return Err(format!("unexpected `{text}` on serial"));
            }
            if run.exited {
                return Err(format!("{ending}, but the kernel must keep running"));
            }
            Ok(())
        }
        Expect::Exit(expected) if run.status == Some(expected) => Ok(()),
        Expect::Exit(expected) => Err(format!("expected exit status {expected}, but {ending}")),
    }
}

/// Prints the last lines of `text`, without terminal escape sequences.
fn print_tail(title: &str, text: &str) {
    let clean = strip_escapes(text);
    let lines: Vec<&str> = clean.lines().collect();
    if lines.is_empty() {
        return;
    }
    println!("--- {title}, last lines:");
    for line in &lines[lines.len().saturating_sub(30)..] {
        println!("  {line}");
    }
}

/// Removes ANSI escape sequences, such as the colors and screen commands
/// that Limine writes to the serial port.
fn strip_escapes(text: &str) -> String {
    let mut clean = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            clean.push(c);
            continue;
        }
        // A control sequence: ESC `[`, parameters, then a final letter.
        if chars.next() == Some('[') {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        }
    }
    clean
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(texts: &'static [&'static str], forbidden: &'static [&'static str]) -> Expect {
        Expect::Output { texts, forbidden }
    }

    fn run(serial: &str, status: Option<i32>) -> Run {
        Run {
            serial: serial.to_string(),
            exited: status.is_some(),
            status,
            ..Run::default()
        }
    }

    #[test]
    fn only_the_name_of_the_cd_entry_is_removed() {
        let name = CD_ENTRY_NAME_START..CD_ENTRY_NAME_START + CD_ENTRY_NAME.len();
        let mut image = vec![1; name.end + 100];
        image[name.clone()].copy_from_slice(CD_ENTRY_NAME);
        remove_cd_entry(&mut image).unwrap();
        for (at, byte) in image.iter().enumerate() {
            assert_eq!(*byte, u8::from(!name.contains(&at)), "byte {at}");
        }
    }

    #[test]
    fn an_image_without_a_cd_entry_is_an_error() {
        assert!(remove_cd_entry(&mut [0; 100]).is_err());
        assert!(remove_cd_entry(&mut vec![0; 40 * 1024]).is_err());
    }

    #[test]
    fn output_passes_when_every_text_is_there() {
        let expect = output(&["booting", "Halting"], &["ERROR"]);
        assert!(judge(expect, &run("booting\nHalting\n", None)).is_ok());
    }

    #[test]
    fn output_fails_when_a_text_is_missing() {
        let expect = output(&["booting", "Halting"], &[]);
        let timed_out = Run {
            timed_out: true,
            ..run("booting\n", None)
        };
        let error = judge(expect, &timed_out).unwrap_err();
        assert!(error.contains("`Halting`") && error.contains("stopped after"));
    }

    #[test]
    fn output_fails_when_the_texts_are_in_the_wrong_order() {
        let expect = output(&["IDT loaded", "Interrupts enabled"], &[]);
        let swapped = run("Interrupts enabled\nIDT loaded\n", None);
        let error = judge(expect, &swapped).unwrap_err();
        assert!(error.contains("no `Interrupts enabled` on serial after"));
        // One line cannot stand for two expected texts.
        let twice = output(&["tick", "tick"], &[]);
        assert!(judge(twice, &run("tick\n", None)).is_err());
        assert!(judge(twice, &run("tick\ntick\n", None)).is_ok());
    }

    #[test]
    fn output_fails_on_a_forbidden_text() {
        let expect = output(&["Halting"], &["[ERROR]"]);
        assert!(judge(expect, &run("[ERROR] x\nHalting\n", None)).is_err());
    }

    #[test]
    fn output_fails_when_qemu_exited() {
        let expect = output(&["Halting"], &[]);
        let error = judge(expect, &run("Halting\n", Some(0))).unwrap_err();
        assert!(error.contains("exited with status 0"));
        let signal = Run {
            exited: true,
            ..run("Halting\n", None)
        };
        assert!(judge(expect, &signal).is_err());
    }

    /// Runs this test program with `--list` in place of QEMU. It prints the
    /// name of every test and exits, like QEMU when the CPU resets after the
    /// last expected line.
    #[test]
    fn watch_sees_that_the_program_exited() {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.arg("--list");
        let expect = output(&["watch_sees_that_the_program_exited"], &[]);
        let run = watch(&mut command, None, expect).unwrap();
        assert!(run.exited && !run.timed_out);
        assert_eq!(run.status, Some(0));
        // The summary comes after the expected text and is not lost.
        assert!(run.serial.contains(" benchmarks"), "{}", run.serial);
        assert!(judge(expect, &run).is_err());
    }

    #[test]
    fn exit_must_match_the_expected_status() {
        assert!(judge(Expect::Exit(EXIT_SUCCESS), &run("", Some(33))).is_ok());
        assert!(judge(Expect::Exit(EXIT_SUCCESS), &run("", Some(35))).is_err());
        assert!(judge(Expect::Exit(EXIT_FAILURE), &run("", Some(35))).is_ok());
        assert!(judge(Expect::Exit(EXIT_SUCCESS), &run("", None)).is_err());
    }

    #[test]
    fn one_failed_case_fails_the_whole_run() {
        let cases = ["first", "second", "third"].map(|name| Case {
            name,
            kernel: Kernel::Main,
            setup: Setup::Plain,
            expect: Expect::Exit(EXIT_SUCCESS),
        });
        let run_with = |failing: &str| {
            run_cases(&cases, |case| {
                let fails = case.name == failing;
                let status = if fails { EXIT_FAILURE } else { EXIT_SUCCESS };
                Ok(run("", Some(status)))
            })
        };
        assert_eq!(run_with("none"), Ok(ExitCode::SUCCESS));
        for case in &cases {
            assert_eq!(run_with(case.name), Ok(ExitCode::FAILURE));
        }
    }

    #[test]
    fn reads_test_executables_from_cargo_messages() {
        let line = r#"{"reason":"compiler-artifact","package_id":"path+file:///x/kernel#0.0.0","manifest_path":"C:\\x\\kernel\\Cargo.toml","target":{"kind":["test"],"crate_types":["bin"],"name":"panic","src_path":"/x/kernel/tests/panic.rs"},"executable":"C:\\x\\target\\deps\\panic-1a2b","fresh":true}"#;
        let (name, path) = test_executable(line).unwrap();
        assert_eq!(name, "panic");
        assert_eq!(path, PathBuf::from(r"C:\x\target\deps\panic-1a2b"));
    }

    #[test]
    fn ignores_other_cargo_messages() {
        let library = r#"{"reason":"compiler-artifact","target":{"kind":["lib"],"name":"kernel"},"executable":null}"#;
        let finished = r#"{"reason":"build-finished","success":true}"#;
        assert!(test_executable(library).is_none());
        assert!(test_executable(finished).is_none());
    }

    #[test]
    fn json_strings_are_unescaped() {
        assert_eq!(
            json_string(r#"{"a":"x\"y\\z\u00e9"}"#, "a").as_deref(),
            Some("x\"y\\zé")
        );
    }

    #[test]
    fn escapes_are_removed() {
        assert_eq!(strip_escapes("\u{1b}[2J\u{1b}[0;31mred\u{1b}[0m."), "red.");
    }

    #[test]
    fn the_pattern_differs_from_page_to_page() {
        let pattern = pattern(3 * 4096);
        let (first, rest) = pattern.split_at(4096);
        let (second, third) = rest.split_at(4096);
        assert!(first != second && second != third && first != third);
    }

    #[test]
    fn every_case_has_a_unique_name() {
        let mut names: Vec<_> = CASES.iter().map(|case| case.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), CASES.len());
    }
}
