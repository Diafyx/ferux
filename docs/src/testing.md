# Testing

Ferux has two kinds of tests: unit tests that run on the host, and tests that boot kernels in QEMU. CI runs both on every pull request, on Linux and on Windows. It also runs the unit tests under Miri, which looks for mistakes in `unsafe` code.

## Unit tests

```sh
cargo test --workspace
```

These are ordinary Rust tests. They run on the host, with the standard library, so they can only test code that does not need the machine: for example the spin lock, the framebuffer format checks, the console and the build tool. `ferux-core` and the kernel library are `no_std` except in these tests.

## Unit tests under Miri

```sh
rustup toolchain install nightly-2026-12-16 --profile minimal --component miri,rust-src
cargo +nightly-2026-12-16 miri test -p ferux-core -p kernel --lib
```

A test can pass even when `unsafe` code breaks a rule of the Rust language. [Miri](https://github.com/rust-lang/miri) runs the unit tests in an interpreter and stops with an error when it sees undefined behavior, such as:

- reading or writing outside an allocation, or after it was freed;
- using memory that was never initialized;
- reading or writing through a pointer that is not aligned;
- a data race between threads.

It also reports memory that is never freed.

Miri needs a nightly version of Rust. CI uses the version above, only for this check. Ferux itself is built with the stable version in `rust-toolchain.toml`.

CI also sets `MIRIFLAGS` to `-Zmiri-strict-provenance`. With it, turning an integer into a pointer is an error, because Miri cannot fully check such a pointer. Without it, Miri only prints a warning.

Miri has limits:

- It checks only the code that the unit tests run, so a pass does not prove that there are no mistakes.
- It cannot run inline assembly, and it does not run the kernel itself. Code that needs the machine is tested in QEMU.
- For threads, it tries one of many possible orders.

Miri is much slower than a normal test run. A test that takes too long does less work under Miri, with `cfg!(miri)`, or is skipped with `#[cfg_attr(miri, ignore = "the reason")]`. A test that reaches inline assembly is skipped the same way. The copy inside the pixel memory of the screen has a plain loop for Miri instead, so Miri does not check the assembly there.

## Tests in QEMU

```sh
cargo xtask test
```

This builds the kernel and the test kernels, then boots each one in QEMU without a window. It needs QEMU and OVMF, set up as described in [Building and running](building.md). The runner reads the serial port from QEMU's standard output and decides whether each test case passed:

| Test case | Kernel | Passes when |
|---|---|---|
| `boot` | The Ferux kernel | The serial output has the boot, GDT, IDT, stack guard pages, screen, bootloader, memory map, frame allocator, page tables, CPU protections, bootloader memory, timer, interrupts, threads, keyboard and last lines, in this order, and no `ERROR`, `WARN` or panic line. |
| `boot_cpu_max` | The Ferux kernel, on a CPU with every feature that QEMU has | As for `boot`. |
| `boot_cpu_intel` | The Ferux kernel, on the same CPU with Intel as its maker | All three [CPU protections](cpu.md#protections-between-the-kernel-and-programs) are on. The kernel logs the [warning about Meltdown](memory.md#protection-against-meltdown), and finishes the boot. |
| `panic` | `kernel/tests/panic.rs` | A panic prints the [panic report](panics.md) with its message and location. |
| `panic_serial_lock` | `kernel/tests/panic_serial_lock.rs` | A panic while the serial lock is held still prints the report. |
| `panic_console_lock` | `kernel/tests/panic_console_lock.rs` | A panic while the console lock is held still prints the report. |
| `panic_message_guard` | `kernel/tests/panic_message_guard.rs` | A panic whose message owns a lock guard prints the report, and interrupts stay off. |
| `boot_info` | `kernel/tests/boot_info.rs` | The [copies of the bootloader's responses](boot.md#copies-of-the-responses) are complete, and the texts are in the kernel image. Without modules in the Limine configuration, there are none. |
| `gdt` | `kernel/tests/gdt.rs` | Ferux's GDT and TSS are loaded, in the kernel image, with the right selectors, and only once. See [CPU setup](cpu.md#testing). |
| `breakpoint` | `kernel/tests/breakpoint.rs` | A breakpoint runs the breakpoint function with every register saved, and the code continues with every register restored. QEMU exits with the success status. |
| `divide_error` | `kernel/tests/divide_error.rs` | A divide error prints its exception report with every register value. |
| `invalid_opcode` | `kernel/tests/invalid_opcode.rs` | An invalid opcode exception prints its report with every register value. |
| `general_protection_fault` | `kernel/tests/general_protection_fault.rs` | A general protection fault prints its report with the error code and every register value. |
| `page_fault` | `kernel/tests/page_fault.rs` | A page fault prints its report with the error code, CR2 and every register value. |
| `machine_check` | `kernel/tests/machine_check.rs` | A machine check that the runner raises prints its report, although the interrupted code has no usable stack. See [CPU setup](cpu.md#machine-checks). |
| `non_maskable_interrupt` | `kernel/tests/non_maskable_interrupt.rs` | The handler of a non-maskable interrupt prints its report, although the interrupted code has no usable stack. See [CPU setup](cpu.md#testing). |
| `foreign_request` | `kernel/tests/foreign_request.rs` | Limine ignores a request from outside `ferux-core`. See [Limine requests](boot.md#limine-requests). |
| `device_page` | `kernel/tests/device_page.rs` | The local APIC registers are mapped, uncached, and read, and wrong addresses are refused. See [Memory](memory.md#testing). |
| `guard_page` | `kernel/tests/guard_page.rs` | A guard page that is unmapped before the switch to Ferux's own page tables stays unmapped. One that is unmapped after it gives a page fault with its address in CR2. |
| `frames` | `kernel/tests/frames.rs` | Every frame of physical memory is allocated, written to, checked and freed, twice. See [Memory](memory.md#testing). |
| `reclaim_memory` | `kernel/tests/reclaim_memory.rs` | The bootloader's memory is added to the free frames and overwritten, and everything still works, also a panic report. See [Memory](memory.md#testing). |
| `address_space` | `kernel/tests/address_space.rs` | Ferux's own page tables map what they should, with the right access, and nothing else. See [Memory](memory.md#testing). |
| `pages` | `kernel/tests/pages.rs` | Kernel memory can be allocated, used and given back, and no frame is lost. See [Memory](memory.md#testing). |
| `user_space` | `kernel/tests/user_space.rs` | The CPU can use the address spaces of programs. Each has its own memory, all of them share the kernel, and no frame is lost. See [Memory](memory.md#testing). |
| `user_copy` | `kernel/tests/user_copy.rs` | Data is copied between the kernel and the memory of a program, in both directions. Wrong addresses are errors. See [Memory](memory.md#testing). |
| `user_space_in_use` | `kernel/tests/user_space_in_use.rs` | Dropping an address space that the CPU uses gives a panic report. |
| `user_mode` | `kernel/tests/user_mode.rs` | Code runs in user mode with its own registers and memory. Everything that it must not do ends its run with the right exception, and the kernel goes on. See [User mode](user-mode.md#testing). |
| `user_mode_cpu_max` | `kernel/tests/user_mode.rs`, on a CPU with every feature that QEMU has | The same, also with AVX. |
| `user_mode_panic` | `kernel/tests/user_mode_panic.rs` | An exception in the kernel still gives a panic report after a program has run. |
| `user_mode_double_fault` | `kernel/tests/user_mode_double_fault.rs` | A double fault while a program runs gives a report with the registers of the program. |
| `user_mode_with_lock` | `kernel/tests/user_mode_with_lock.rs` | Running a program while a lock is held gives a panic report. |
| `user_mode_preemption` | `kernel/tests/user_mode_preemption.rs` | Programs that do not give up the CPU core share it with each other and with the kernel, also one that never ends. Each one goes on after a pause with its own registers and memory. See [User mode](user-mode.md#testing). |
| `system_calls` | `kernel/tests/system_calls.rs` | Programs make system calls, go on with the answer, and end themselves with an exit code. No other `int` instruction works, except for the breakpoint. See [System calls](system-calls.md#testing). |
| `program_calls` | `kernel/tests/program_calls.rs` | Programs write text to the log, read the time and sleep. Wrong addresses and lengths give an error, and their text does not appear. |
| `user_mode_threads` | `kernel/tests/user_mode_threads.rs` | Many threads run programs that end, while the timer switches between them. No page fault gets the address of another one, and no frame is lost. |
| `page_after_free` | `kernel/tests/page_after_free.rs` | A read of kernel memory that was given back gives a page fault with its address in CR2. |
| `heap` | `kernel/tests/heap.rs` | `Box`, `Vec`, `String` and `BTreeMap` work, also over many frames, freed memory is used again, and running out of memory is an error. See [Kernel heap](heap.md#testing). |
| `heap_out_of_memory` | `kernel/tests/heap_out_of_memory.rs` | A failed allocation that the code does not handle gives a panic report with its size. |
| `heap_interrupt` | `kernel/tests/heap_interrupt.rs` | An interrupt handler that allocates gives a panic report. |
| `write_code` | `kernel/tests/write_code.rs` | A write to a function gives a page fault. |
| `write_constant` | `kernel/tests/write_constant.rs` | A write to a constant gives a page fault. |
| `write_constant_direct_map` | `kernel/tests/write_constant_direct_map.rs` | The same write through the direct map gives a page fault too. |
| `modules` | `kernel/tests/modules.rs` | The files that Limine loads next to the kernel have the right names, sizes and contents, also after all free memory was overwritten. See [Memory](memory.md#testing). |
| `write_module` | `kernel/tests/write_module.rs` | A write to such a file gives a page fault. |
| `run_data` | `kernel/tests/run_data.rs` | A jump to a variable gives a page fault. |
| `run_direct_map` | `kernel/tests/run_direct_map.rs` | A jump to a frame in the direct map gives a page fault. |
| `target_refused` | `kernel/tests/target_refused.rs` | The functions that the five cases above use for the write and the jump refuse an access that the page tables allow. |
| `read_program_memory` | `kernel/tests/read_program_memory.rs`, on a CPU with every feature that QEMU has | The kernel reads the memory of a program, which gives a page fault. See [CPU setup](cpu.md#testing). |
| `write_program_memory` | `kernel/tests/write_program_memory.rs`, on a CPU with every feature that QEMU has | The same for a write. |
| `run_program_code` | `kernel/tests/run_program_code.rs`, on a CPU with every feature that QEMU has | The same for a jump to the code of a program. |
| `stack_overflow` | `kernel/tests/stack_overflow.rs` | On Ferux's own page tables, a function that calls itself without end gives a double fault report that names the kernel stack overflow. See [CPU setup](cpu.md#the-kernel-stack). |
| `stack_probe` | `kernel/tests/stack_probe.rs` | A stack frame larger than the kernel stack gives the same report, because stack probes hit the guard page. |
| `exception_stacks` | `kernel/tests/exception_stacks.rs` | The stacks for machine checks, non-maskable interrupts and double faults overflow one after the other. Each time, a double fault report names the stack. An overflow during the last report halts the CPU core, and the machine does not reset. See [CPU setup](cpu.md#when-an-exception-stack-overflows). |
| `lock_interrupts` | `kernel/tests/lock_interrupts.rs` | Interrupts are off while a lock is held, also when two locks are released in the order they were taken, and inside `without_interrupts`. They come back on only if they were on before. Enabling them is refused before the IDT, while a lock is held and inside a handler. Code may wait only if interrupts are on, no lock is held, and neither `without_interrupts` nor a handler is running. Code that holds a lock continues after a breakpoint. Interrupts also stay off while a lock is held that `wait_for` returned. See [Locks and interrupts](locks.md#locks-and-interrupts). |
| `handler_lock` | `kernel/tests/handler_lock.rs` | A handler that returns without releasing its lock gives a panic report. A lock that the interrupted code holds is allowed. |
| `context_switch` | `kernel/tests/context_switch.rs` | Every register that a function must keep has its value after 10,000 switches to a second stack and back. Each side has its interrupts on or off as before, and the stack is aligned, has guard pages and is freed. A switch inside a handler gives a panic. See [Threads](threads.md#testing). |
| `threads` | `kernel/tests/threads.rs` | Threads take turns in a fixed order, know their number and name, and end. Starting them too early or twice is an error, and yielding in a handler gives a panic. See [Threads](threads.md#testing). |
| `thread_ticks` | `kernel/tests/thread_ticks.rs` | Threads keep their values, and interrupts stay on, while timer interrupts arrive between many switches. |
| `preemption` | `kernel/tests/preemption.rs` | The timer pauses threads that never give up the CPU core, and each of them gets at least 10 turns. See [Threads](threads.md#testing). |
| `preemption_registers` | `kernel/tests/preemption_registers.rs` | All general-purpose registers of three threads keep their values while the timer switches between them. |
| `preemption_breakpoint` | `kernel/tests/preemption_breakpoint.rs` | A breakpoint does not switch threads when the turn is over, with a lock held or with interrupts off. The next device interrupt does. |
| `thread_log` | `kernel/tests/thread_log.rs` | Lines of threads that log without a pause do not mix, and all threads make progress. |
| `thread_memory` | `kernel/tests/thread_memory.rs` | Starting a thread without enough memory is an error that loses no memory. After 1,000 threads, as many frames are free as after the first 20. |
| `wait_queue` | `kernel/tests/wait_queue.rs` | Threads wait for events and are woken by other threads and by the timer interrupt, and no event is missed. The idle thread runs only while all others wait. See [Threads](threads.md#testing). |
| `join` | `kernel/tests/join.rs` | A thread waits for the end of another one and gets its result. Every result is dropped once, and no memory is lost. See [Threads](threads.md#testing). |
| `join_itself` | `kernel/tests/join_itself.rs` | A thread that waits for its own end gives a panic report with its name. |
| `measurements` | `kernel/tests/measurements.rs` | The [measurements](#measurements) of stacks, of the time with interrupts off and of the context switch cover what the kernel does on purpose. |
| `sleep` | `kernel/tests/sleep.rs` | Threads sleep for at least their time and wake in the right order, also next to a busy thread. The idle thread runs while all of them sleep. See [Threads](threads.md#testing). |
| `sleep_with_lock` | `kernel/tests/sleep_with_lock.rs` | A thread that sleeps while it holds a lock gives a panic report with its name. |
| `stress` | `kernel/tests/stress.rs` | Many threads do mixed work at the same time. All sums are right, and all memory is free again. See [below](#the-stress-test). |
| `wait_with_lock` | `kernel/tests/wait_with_lock.rs` | A thread that waits while it holds a lock gives a panic report with its name. |
| `mutex` | `kernel/tests/mutex.rs` | Threads that share a mutex lose no change, also if they let others run while they hold it. They get it in the order in which they asked for it. See [Locks](locks.md#testing). |
| `mutex_twice` | `kernel/tests/mutex_twice.rs` | A thread that locks a mutex twice gives a panic report with its name. |
| `mutex_with_lock` | `kernel/tests/mutex_with_lock.rs` | A thread that locks a mutex while it holds a spin lock gives a panic report with its name. |
| `mutex_in_handler` | `kernel/tests/mutex_in_handler.rs` | A handler that tries to lock a mutex gives a panic report. |
| `mutex_message_guard` | `kernel/tests/mutex_message_guard.rs` | A panic whose message owns the guard of a mutex prints the complete report. |
| `yield_with_lock` | `kernel/tests/yield_with_lock.rs` | A thread that yields while it holds a lock gives a panic report with its name. |
| `thread_end_with_lock` | `kernel/tests/thread_end_with_lock.rs` | A thread that ends while it holds a lock gives a panic report with its name. |
| `thread_stack_overflow` | `kernel/tests/thread_stack_overflow.rs` | An overflow of the stack of a thread gives a double fault report that says so, with the name of the thread. |
| `timer_ticks` | `kernel/tests/timer_ticks.rs` | 50 timer ticks arrive, only the timer line is unmasked, and a second `timer::init` is refused. See [Interrupts and timer](interrupts.md#testing). |
| `timer_log` | `kernel/tests/timer_log.rs` | The tick function and the main code both write to the log, without a deadlock. |
| `keyboard` | `kernel/tests/keyboard.rs` | The keys that the runner presses arrive as the expected keys and characters. See [Keyboard](keyboard.md#testing). |
| `keyboard_log` | The Ferux kernel | The kernel logs the keys that the runner presses. |
| `keyboard_missing` | The Ferux kernel, in a machine without a PS/2 controller | The kernel logs a warning that it found no controller, and finishes the boot. |
| `timer_missing` | The Ferux kernel, in a machine without a PIT | The kernel logs a warning that the timer gives no interrupts, and finishes the boot without a keyboard. See [Interrupts and timer](interrupts.md#a-timer-that-gives-no-interrupts). |
| `runner_pass` | `kernel/tests/runner_pass.rs` | QEMU exits with the success status. |
| `runner_fail` | `kernel/tests/runner_fail.rs` | QEMU exits with the failure status. |

The cases for the Ferux kernel boot the kernel from the boot directory. Without `--release`, this is the same file that `cargo xtask run` boots. Cargo builds the kernel a second time together with the test kernels, with the features that only they need. The runner does not boot that file. The release image is checked like the `boot` case, see below.

`cargo xtask test --release` runs the same cases with release builds, because a mistake in low-level code can show up only after the compiler has optimized it. CI runs the debug builds on Linux and Windows, and the release builds on Linux.

A case that checks the serial output looks for its expected texts in a fixed order: each one must come after the end of the one before it.

Such a case also fails if QEMU exits by itself. These kernels halt or wait at the end, so QEMU keeps running until the runner stops it. If the CPU resets, for example because of a triple fault, QEMU exits without any message on the serial port. The runner waits half a second after the last expected line, so it also notices a reset shortly after it.

Each test case may run for 120 seconds. When it fails, the runner prints the reason and the last lines of the serial output, and `cargo xtask test` exits with an error.

### Pressing keys

A test case can have a `Setup` that differs from a plain boot: extra QEMU options, [files for the kernel](#files-for-a-test-kernel), or commands for the QEMU monitor. For the commands, the runner listens on a free TCP port on `127.0.0.1` and starts QEMU with its monitor connected to that port. Once the serial output contains a given text, the runner sends the commands: `sendkey` presses a key, and `mce` raises a machine check. This works the same on Linux and Windows.

### Files for a test kernel

A test case with `Setup::Modules` lists the [modules](boot.md#modules) that its kernel needs. Each one has a name and a function that makes its contents, so the files are the same on Linux and Windows, and none of them is in the repository. The runner writes them to the boot directory of the case, `target/test-boot/<case>/`. All other cases have the modules of the Ferux kernel, which are none for now.

### Measurements

Test kernels can measure three things with `ferux_core::measure`:

| Function | What it measures |
|---|---|
| `stack_use` | How much of its stack each thread has used at most. A new stack is filled with a known value. When the thread has ended, the part from the lowest address on that still has this value was never used. The handlers of device interrupts run on the stack of the thread that they stop, so their part is included. Threads with the same name share an entry, which names the one that used the most. |
| `take_interrupts_off` | How long interrupts were off, from the moment when code turns them off, or a handler starts, until they are on again. |
| `take_switches` | How long the context switch takes, from one thread to the next. The choice of the next thread does not count. |

The two times are in cycles of the CPU's time stamp counter. Ferux does not know how long a cycle is, and in QEMU the counter also runs while the host does something else. So these numbers are for reading and comparing, and no test case fails because one of them is large.

The Cargo feature `measurements` turns on the code that measures. Like `qemu-exit`, only the test kernels enable it. The Ferux kernel does not contain this code. The main thread and the idle thread never end, so their stacks are not measured.

### The stress test

The other test kernels look at one part each. `stress` finds mistakes that show up only when many things happen together. It has several rounds. In each round, some threads do a fixed number of steps, in a random order:

- they use memory on the heap and check its contents later;
- they start another thread, wait for its end and check its result;
- they sleep;
- they send items to other threads through a small buffer, with wait queues, and sometimes wait until the item has arrived;
- they change shared values behind both kinds of [locks](locks.md).

After each round, the sums of all threads must match. As many bytes of the heap must be in use as after the first round, and not even the stack of one thread may be missing. If a thread makes no progress for 1,000 ticks, the test ends with a message that says which one.

The random numbers have a fixed start value, which is in the log. So every run does the same work, but the order of the threads depends on the timer. Another start value gives other work.

At the end, the log has the [measurements](#measurements): the deepest use of the stacks, the longest time with interrupts off in each round, without the lines of the log itself, and the time for a context switch.

To run it for longer, raise `ROUNDS` in `kernel/tests/stress.rs`, and `TIMEOUT` in `xtask/src/test.rs` if a run then takes more than two minutes.

## Testing the release image

```sh
cargo xtask image
cargo xtask check-image target/image/ferux-x86_64.iso
```

`cargo xtask image` builds the [release image](releases.md). `cargo xtask check-image` boots an ISO image in QEMU and checks it like the `boot` case. CI runs both on every pull request on Linux, and the release workflow checks the exact file that it then publishes.

The image boots twice:

| Case | Drive | What the firmware uses |
|---|---|---|
| `image_cd` | A CD drive | The boot entry for CDs (El Torito) |
| `image_usb` | A read-only USB drive on an xHCI controller | The EFI system partition in the partition table (GPT) |

OVMF, the firmware in QEMU, also uses the entry for CDs on a USB drive if it finds no GPT. A missing partition could then go unnoticed. So `image_usb` boots a copy of the image, `target/image-usb.iso`, in which the name of this entry is overwritten with zeros. Nothing else is different.

## Test kernels

A test kernel is a file in `kernel/tests/`. It is a complete kernel with its own entry point and panic handler, and it uses the kernel library. Each one is listed in `kernel/Cargo.toml` with `harness = false`, because a kernel cannot use the standard test harness, and `test = false`, because it does not run on the host. Each test kernel boots on its own, so a test that panics cannot affect the others.

A test kernel can end QEMU with a result. QEMU's `isa-debug-exit` device, which the runner adds at I/O port `0xF4`, stops QEMU when a value is written to its port:

```rust,ignore
use ferux_core::qemu::{self, Outcome};

qemu::exit(Outcome::Success); // QEMU exits with status 33
qemu::exit(Outcome::Failure); // QEMU exits with status 35
```

`ferux_core::qemu` is behind the `qemu-exit` feature, which only the test kernels enable, through the kernel's dev-dependencies. So the Ferux kernel itself never writes to port `0xF4`, which may belong to another device on real hardware.

The `runner_pass` and `runner_fail` cases check the runner itself: a test kernel that reports a failure must not pass.

## Adding a test kernel

1. Add `kernel/tests/<name>.rs`, based on an existing test kernel.
2. List it in `kernel/Cargo.toml` as a `[[test]]` with `harness = false` and `test = false`.
3. Add a case to `CASES` in `xtask/src/test.rs` that says how to boot the kernel, and what it must print or how it must exit. If the kernel needs files, list them in the `Setup` of the case.
