# CPU setup

This chapter describes the tables that Ferux sets up in the CPU at boot, the kernel stack, and how Ferux handles CPU exceptions. Limine starts Ferux in 64-bit mode with its own Global Descriptor Table (GDT), in bootloader-reclaimable memory that Ferux [reuses](memory.md#reusing-the-bootloaders-memory) later in the boot, and with no Interrupt Descriptor Table (IDT). So Ferux builds its own tables in the kernel image and loads them early in boot. The code is in `ferux-core/src/cpu/gdt.rs`, `ferux-core/src/cpu/idt.rs`, `ferux-core/src/cpu/protection.rs` and `ferux-core/src/stack.rs`.

## The Global Descriptor Table

The GDT is a table of *segment descriptors*. In 64-bit mode, the CPU ignores most of what segments used to do, such as the base address and the size of code and data. The GDT is still needed for three things:

- The code segment tells the CPU to run 64-bit code, and in which ring. Ring 0 is the most privileged level, the one the kernel runs in. Ring 3 is *user mode*, the level for programs.
- The stack segment register gets a data segment for the same ring.
- The GDT holds the descriptor of the Task State Segment, described below.

A *selector* picks an entry: it is the entry's offset in the table. Ferux's GDT has these entries:

| Selector | Entry |
|---|---|
| `0x00` | The null descriptor. The CPU never uses the first entry. |
| `0x08` | Kernel code: 64-bit code, ring 0. |
| `0x10` | Kernel data: writable data, ring 0. |
| `0x18` | User data: writable data, ring 3. |
| `0x20` | User code: 64-bit code, ring 3. |
| `0x28` | The TSS descriptor. A 64-bit TSS descriptor takes two entries. |

The two user segments are for code in [user mode](user-mode.md). The low two bits of a selector are a ring number, so programs see `0x1b` as their data selector and `0x23` as their code selector.

The order of the segments is not free. The `syscall` and `sysret` instructions, a fast way into the kernel and back, compute the selectors:

| Instruction | Code segment | Stack segment |
|---|---|---|
| `syscall` | A selector from a CPU register, here `0x08` | The entry after it: `0x10` |
| `sysret` to 64-bit code | A second selector from that register, plus 16, here `0x10` + 16 = `0x20` | The same selector plus 8: `0x18` |

So the user data segment comes before the user code segment. Ferux does not use these instructions yet.

The code and data descriptors have their *accessed* bit set already, so the CPU never has to write it. The table is still in writable memory, because loading the task register marks the TSS descriptor as busy.

## The Task State Segment and the IST stacks

In 64-bit mode, the Task State Segment (TSS) holds no task state, only stack addresses. One of them is the stack pointer for ring 0: the CPU loads it when an exception or an interrupt stops code in ring 3. `user_mode::run` writes it before each [run of a program](user-mode.md#the-way-into-user-mode-and-back), and a thread switch writes it when it [continues a program](user-mode.md#interrupts-while-a-program-runs). The *Interrupt Stack Table* (IST) has up to seven more stacks, which the CPU can switch to before it runs the handler of an exception, whatever the stack pointer was before.

Some exceptions need this. A double fault often happens because the stack itself is broken, for example after a stack overflow. A handler that runs on the broken stack would fault again, and the CPU would reset. With its own stack, the handler can still print a report.

Ferux has three IST stacks of 16 KiB each, static in the kernel image:

| IST entry | Used for |
|---|---|
| 1 | Double fault |
| 2 | Non-maskable interrupt |
| 3 | Machine check |

The [IDT entries](#the-interrupt-descriptor-table) for these three exceptions select these stacks. Each IST stack has a [guard page](memory.md#guard-pages) right below it, like the kernel stack. See [When an exception stack overflows](#when-an-exception-stack-overflows).

A non-maskable interrupt (NMI) can reach the CPU core through the LINT1 pin of its local APIC, or as a message from a device or from another core. Limine masks the pin, and Ferux does not unmask it yet, so nothing arrives that way. The mask has no effect on messages. An NMI that does arrive is fatal and ends in a report, unless another panic report is already running.

The TSS has no I/O permission bitmap, so code in user mode cannot use any I/O port. The stack pointers for rings 1 and 2 are unused.

## The kernel stack

Limine starts the kernel on a stack of at least 64 KiB, in bootloader-reclaimable memory. Nothing below that stack stops an overflow: a deep chain of calls, or a function with a large stack frame, would silently overwrite whatever memory is below it.

So the entry point switches to Ferux's own kernel stack before it calls the kernel's main function. The kernel stack is 64 KiB, static in the kernel image, with one [guard page](memory.md#guard-pages) right below it. The switch happens only once: a second call of the entry code panics, because the kernel stack is in use by then.

The kernel calls `ferux_core::stack::protect` once, right after `idt::init`, and logs `Stack guard pages unmapped`. It unmaps the guard pages of the kernel stack and of the three IST stacks with `unmap_guard_page`, so it is refused in the same cases, and a second call is refused because the pages are no longer mapped.

When the stack overflows, the next access to the stack touches the guard page, and the CPU raises a page fault. To start the page fault handler, the CPU pushes the exception frame on the same stack, which faults again. A page fault while the CPU starts the handler of a page fault is a *double fault*. The double fault handler runs on its own IST stack, so it can still print a report:

```text
KERNEL PANIC: CPU exception: double fault (vector 8), error code 0x0
  kernel stack overflow: CR2 is in the guard page
  CR2=0xffffffff80019fe8
  ...
```

The kernel target uses *stack probes*: a function whose stack frame is larger than a page first touches each page of its frame, from the top down. So a large frame cannot jump over the guard page into the memory below it.

The other [threads](threads.md#stacks) have stacks of their own in kernel memory, also with a guard page. There, the report says `thread stack overflow`, and its last line has the name of the thread.

### When an exception stack overflows

The three handlers with their own stack end in a [panic report](panics.md), which runs on the same stack. If the handler or the report needs more than the 16 KiB of an IST stack, it touches the guard page and the CPU raises a page fault, instead of silently overwriting other memory. The page fault handler has no stack of its own, so the CPU cannot save its state either, and that gives a double fault, as on the kernel stack.

The CPU starts every double fault handler at the top of IST stack 1. This is also true if a double fault handler is already running there:

| Stack that overflows | Where the next double fault handler runs |
|---|---|
| Non-maskable interrupt or machine check | On the double fault stack |
| Double fault | At the top of the same stack. It overwrites what the first handler left there. The first handler never runs again, so nothing needs that. |

So the CPU does not reset, also when the double fault stack overflows. It would go into its [shutdown state](#machine-checks) only if another fault stopped it from *starting* the double fault handler. That needs something worse than an overflow, such as a broken IDT.

What appears on the serial port and the screen depends on when the overflow happens:

- **Before a panic report has started:** the new double fault prints a full report. It names the stack, for example `double fault stack overflow: CR2 is in the guard page`.
- **While a panic report is running:** the second panic halts the CPU core without a message (see [Panics during a report](panics.md#panics-during-a-report)). The first report ends in the middle, and nothing says why. The computer does not reset.

## Loading the tables

`ferux_core::cpu::gdt::init` builds and loads the tables:

1. It writes the TSS, with the tops of the IST stacks, and the GDT, with the TSS address in its descriptor.
2. `lgdt` loads the GDT.
3. A far return reloads the code segment register (CS) with the kernel code selector. CS cannot be written with a plain `mov`.
4. The stack segment register (SS) and DS, ES, FS and GS are loaded with the kernel data selector. In 64-bit mode their base is 0, so memory accesses do not change. Ferux does not use the FS and GS base registers.
5. `ltr` loads the task register with the TSS selector.
6. `lldt` loads the null selector, which turns off the *Local Descriptor Table* (LDT). This is a second table of segments, which Ferux does not use. After a reset, the CPU expects it in the first 64 KiB of the address space, in the half for programs, although nothing is mapped there. Limine turns it off too, but the kernel does not depend on that.

The kernel calls `gdt::init` once, right after the log is set up, and logs `GDT and TSS loaded`. A second call changes nothing and returns an error, because the TSS descriptor is busy after the first `ltr`, and loading it again would fault.

`gdt::active` returns the tables and selectors that the CPU uses at the moment, as the CPU reports them.

## The Interrupt Descriptor Table

When an exception or an interrupt happens, the CPU looks up its *vector*, a number from 0 to 255, in the IDT, and runs the handler that the entry points to. Vectors 0 to 31 are CPU exceptions, such as a page fault (14). Vectors 32 to 255 are for hardware and software interrupts.

Ferux's IDT has an entry for each of the 256 vectors. Every entry is an *interrupt gate*: the CPU disables interrupts before the handler runs, and the handler runs in the kernel code segment, in ring 0. Each gate also has a *privilege level*, which says up to which ring the instructions `int` and `int3` can use it. It is 3 for two vectors: for the breakpoint, so that a program can use `int3`, and for vector 128 (`0x80`), with which a program makes a [system call](system-calls.md). It is 0 for all other vectors. A program that tries `int 14`, for example, gets a general protection fault, and cannot pretend that a page fault happened. The CPU ignores this level for exceptions that it raises itself and for interrupts from devices.

Three entries switch to an IST stack first:

| Vector | Exception | IST stack |
|---|---|---|
| 2 | Non-maskable interrupt | 2 |
| 8 | Double fault | 1 |
| 18 | Machine check | 3 |

`ferux_core::cpu::idt::init` builds the IDT and loads it with `lidt`. The kernel calls it once, right after `gdt::init`, and logs `IDT loaded`. It returns an error if the GDT is not loaded yet, because the entries use its code segment and IST stacks, or if the IDT is loaded already. At the end, it turns on the exception for [machine checks](#machine-checks), and turns off the [instructions that programs must not use](user-mode.md#what-a-program-can-use).

## Machine checks

A *machine check* means that the CPU found a hardware error, for example in memory or on a bus. The CPU raises the exception only if the MCE bit in its control register CR4 is set. With the bit clear, it enters its *shutdown state* instead: it stops running instructions, and many computers then reset. Nothing is reported. The Limine boot protocol starts the kernel with the bit clear. So `idt::init` sets it right after `lidt`, if the CPU has the exception. From then on, a machine check on this CPU core normally ends in a report like any other fatal exception. If one arrives while another panic report is running, the CPU core halts at once, and the first report may be cut off. If the firmware left the CPU's flag for a machine check in progress set, the CPU still shuts down. RIP in this report is not always the instruction that caused the error.

The bit exists once for each core. Many CPUs send a machine check to several cores at once. Ferux runs on one core and does not set the bit on the others. If it is clear on one of them, the computer can still reset, also before the report is complete.

The CPU keeps the details of a hardware error in *machine check banks*. Each bank also has bits that choose which errors raise the exception. AMD CPUs turn these bits off at a reset, and on Intel CPUs their value after a reset is undefined, so software must set them. Ferux does not read or set up the banks yet. So the report does not say which hardware failed, and which errors raise the exception depends on how the firmware left the banks.

## Entry stubs

For some exceptions the CPU pushes an *error code* on the stack, with details about the fault. For others it pushes nothing. So each vector has a small entry stub, written as a naked function, which is a function without any code added by the compiler:

1. If the CPU pushed no error code, the stub pushes 0 in its place.
2. The stub pushes its vector number and jumps to the shared entry routine.

The CPU pushes an error code for vectors 8, 10 to 14, 17, 21, 29 and 30.

The entry routine then:

1. Pushes all 15 general-purpose registers. The stack now holds a complete `Frame`: the registers, the vector, the error code, and what the CPU pushed (RIP, CS, RFLAGS, RSP and SS).
2. Loads [fixed flags](#flags-in-a-handler) into RFLAGS.
3. Aligns the stack to 16 bytes, as the calling convention requires, and calls `dispatch` in Rust with the address of the frame.
4. When `dispatch` returns, which can be after [other threads](threads.md#when-a-turn-is-over) have run, restores the registers, drops the vector and the error code, and returns to the interrupted code with `iretq`. If the exception has ended the [run of a program](user-mode.md), the routine returns to the kernel code that started the run instead.

The routine does not save the SSE registers. The kernel is built for a target that uses no SSE registers, and that target has no *red zone*, an area below the stack pointer that functions may use without moving it. So the handler cannot overwrite anything that the interrupted code still needs. If SSE is turned on for the whole kernel, for example with `-C target-feature=+sse`, the build fails.

### Flags in a handler

The interrupted code can have any flags set, and code in user mode can choose most of them itself. The CPU clears some of them when it starts a handler, but not these two:

- The *direction flag* makes string instructions run from high addresses to low ones. Rust code expects it to be clear, and would copy memory in the wrong direction.
- The *alignment check flag* has a second meaning in ring 0. Some CPUs can stop the kernel from using user memory by mistake (SMAP). This flag turns [that protection](#protections-between-the-kernel-and-programs) off.

So the entry routine loads one fixed value, `0x2`: all flags are clear, and bit 1 is always set. This also keeps interrupts off, as the interrupt gate left them. Not every CPU has `clac`, the instruction that clears only the alignment check flag, but loading a fixed value works on all of them.

The flags of the interrupted code are in the frame. `iretq` loads them from there, so the code continues with its own flags.

`Frame::from_user_mode` says whether the interrupted code ran in user mode. It reads the ring from the low two bits of the saved CS.

## Exception reports

An exception of code in user mode ends the [run of that program](user-mode.md#the-way-into-user-mode-and-back), and the kernel goes on. The rest of this section is about the kernel, and about the [three exceptions](user-mode.md#exceptions-that-still-stop-the-kernel) that stop it also while a program runs.

`dispatch` handles a breakpoint and returns. Every other exception is fatal: `dispatch` panics with a report of the saved state, so the [panic handler](panics.md) prints it on the serial port and the screen and halts the CPU core. A page fault or double fault report also has CR2, the address that the code tried to use. A double fault does not set CR2 itself, so there CR2 holds the address of the last page fault, which often caused the double fault. If CR2 is in the guard page below a stack, the report names that stack after the first line, for example `kernel stack overflow: CR2 is in the guard page` (see [The kernel stack](#the-kernel-stack)). The last line has the [thread](threads.md) that ran, if threads are started. A report from a kernel without threads looks like this:

```text
KERNEL PANIC: CPU exception: page fault (vector 14), error code 0x0
  CR2=0xffffffffffffffff
  RIP=0xffffffff8000c2d7 CS=0x0000000000000008 RFLAGS=0x0000000000000082
  RSP=0xffffffff80035f90 SS=0x0000000000000010
  RAX=0x1111111111111111 RBX=0x2222222222222222 RCX=0x3333333333333333
  RDX=0x4444444444444444 RSI=0x5555555555555555 RDI=0x6666666666666666
  RBP=0x7777777777777777 R8 =0x8888888888888888 R9 =0x9999999999999999
  R10=0xaaaaaaaaaaaaaaaa R11=0xbbbbbbbbbbbbbbbb R12=0xcccccccccccccccc
  R13=0xdddddddddddddddd R14=0xeeeeeeeeeeeeeeee R15=0xffffffffffffffff
  at ferux-core/src/cpu/idt.rs:523:5
```

For a fault, RIP is the address of the instruction that caused it. The error code is only shown for exceptions that have one.

`dispatch` also handles the timer interrupt on vector 32 and the [keyboard](keyboard.md) interrupt on vector 33, and ignores spurious interrupts, as described in [Interrupts and timer](interrupts.md). Vector 128 (`0x80`) is for system calls of programs, and no device may use it. Any other interrupt on vectors 32 to 255 is fatal, also vector 128 in the kernel itself, and its report starts with `unexpected interrupt (vector N)`. Drivers for more of these vectors come later.

## Protections between the kernel and programs

The kernel may use all mapped memory, also the pages of a [program](memory.md#memory-of-programs). It never has to: it copies data of a program through its own mapping of the memory. But a mistake could lead it to an address that a program chose. Then it would use data of the program as its own, or even run code of the program in ring 0. Modern CPUs have three switches in CR4 that protect the border between the two:

| Switch | Effect |
|---|---|
| SMEP, *supervisor-mode execution prevention* | The kernel cannot run code in pages that are open to programs. |
| SMAP, *supervisor-mode access prevention* | The kernel cannot read or write such pages, as long as the alignment check flag is clear. |
| UMIP, *user-mode instruction prevention* | In user mode, `sgdt`, `sidt`, `sldt`, `str` and `smsw` cause a general protection fault. Without it, a program can read the addresses of the tables in this chapter, and a part of CR0. |

With SMEP and SMAP, such a mistake is a page fault, and the report shows where it happened. Without them, nobody would notice it.

`paging::init` turns on each one that the CPU has, after the switch to Ferux's own page tables. A program cannot run before that. The kernel then logs the result. `off` means that the CPU does not have the protection:

```text
[INFO ] CPU protections: SMEP on, SMAP on, UMIP on
```

The default CPU of QEMU has none of the three. `cargo xtask run -- -cpu max` boots on one that has all of them.

Some other kernels, such as Linux, turn SMAP off for a moment when they copy data of a program. Ferux never does, because the copy does not use the addresses of the program. A program can set the alignment check flag, but the entry routine [clears it](#flags-in-a-handler) before any Rust code runs, and nothing else in the kernel sets it.

The switches exist once for each core. Ferux runs on one core for now.

## Breakpoints

A breakpoint (`int3`) in the kernel is not fatal. `idt::init` takes a function that runs for each breakpoint. The kernel passes `log::report_breakpoint`, which logs the line `Breakpoint, continuing at RIP=` with the address of the instruction after `int3`. The function runs with interrupts disabled. If it waits for a lock that the interrupted code holds, the CPU core hangs.

## Testing

The `gdt` test kernel calls `gdt::init`, then checks that:

- the GDT and the TSS are in the kernel image, and the bootloader's GDT was not;
- CS, SS and the task register hold Ferux's selectors;
- a second call to `gdt::init` is refused.

The exception test kernels use functions from `ferux_core::cpu::trigger`, which only the test kernels build, through the `exception-tests` Cargo feature. Each function loads every general-purpose register except RSP with a known value, such as `0x1111111111111111` in RAX, then causes an exception with an instruction that changes no register. So the report must show exactly these values, which proves that the entry routine saved each register in its place.

| Test kernel | Exception | Checks |
|---|---|---|
| `breakpoint` | Breakpoint | `idt::init` is refused before the GDT and a second time. The breakpoint function runs once and sees every register value. Every register has its value again after the code continues. A second breakpoint has the direction flag and the alignment check flag set: the frame shows them set, the breakpoint function runs with both clear, and they are set again when the code continues. |
| `divide_error` | Divide error, from a division by a zero in memory | The report has the exception, the selectors and every register value, and no CR2. |
| `invalid_opcode` | Invalid opcode, from `ud2` | As for `divide_error`. |
| `general_protection_fault` | General protection fault, from a read at a non-canonical address | As for `divide_error`, with error code 0. |
| `page_fault` | Page fault, from a read at the unmapped address `0xffffffffffffffff` | As for `divide_error`, with error code 0 and CR2 set to the address. |

The `machine_check` test kernel switches to Ferux's own page tables, loads the registers in the same way, sets the stack pointer to an address without memory, and sleeps. The test runner then raises a machine check with the `mce` command of the QEMU monitor. The report must show the values of RAX, RBX and RCX and the broken stack pointer. This proves that the exception is turned on, and that its handler runs on its own IST stack: on the broken stack, the CPU could not even save its state.

The `non_maskable_interrupt` test kernel also switches to Ferux's own page tables and sets the stack pointer to an address without memory, then runs the handler with the instruction `int 2`. The report must show the values of RAX, RBX and RCX and the broken stack pointer, which proves that this handler runs on its own IST stack too. The test does not cover how a real non-maskable interrupt reaches the CPU core.

Two more test kernels overflow the kernel stack with plain Rust code, without `trigger`. Both unmap the guard pages first, and both must end with a double fault report that has the `kernel stack overflow` line and CR2:

| Test kernel | How it overflows the stack |
|---|---|
| `stack_overflow` | A function calls itself without end. Each call has a small stack frame, so the stack reaches the guard page one call at a time. |
| `stack_probe` | A function has a stack frame twice as large as the kernel stack. Without stack probes, the frame would reach past the guard page. |

The `exception_stacks` test kernel overflows all three IST stacks in one boot, with a panic handler that starts an endless chain of calls. The test runner raises a machine check, and its stack overflows. The double fault handler then raises a non-maskable interrupt, whose stack overflows too, and at last the double fault stack overflows. Each overflow must give a double fault report that names the right stack. After the last report, the double fault stack overflows once more while the report is still running. The CPU core must halt then, and the machine must not reset.

These test kernels check the protections between the kernel and programs, on the QEMU CPU with every feature. The first two run a program before, which sets the alignment check flag. Then the kernel uses an address of the program:

| Test kernel | What the kernel does | Error code of the page fault |
|---|---|---|
| `read_program_memory` | Reads memory that the program can read | `0x1`, a page that is mapped |
| `write_program_memory` | Writes to memory that the program can write to | `0x3`, a write to a page that is mapped |
| `run_program_code` | Jumps to code of the program | `0x11`, an instruction fetch from a page that is mapped |

The `user_mode` test kernel checks the five instructions that UMIP forbids, and that they work on a CPU without it.

Unit tests check the encoding of the descriptors and the IDT entries, the order of the segments, which vectors have an error code and switch stacks, that the TSS has no I/O permission bitmap, that only the breakpoint and the system calls are open to user mode, that no device has the vector for system calls, that a frame knows whether it is from user mode, the text of the reports, that a guard page is right below each stack, that an address in a guard page gives the name of its stack, which protections are turned on for which CPU, and which CPUs get the [warning about Meltdown](memory.md#protection-against-meltdown).
