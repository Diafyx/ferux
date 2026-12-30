# Changelog

All notable changes to Ferux are listed in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and Ferux follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.0] - 2026-12-30

Multitasking. Ferux runs several kernel threads that take turns on the CPU core, and the timer switches between them.

### Added

- Kernel threads. `thread::spawn` starts a closure in a thread of its own, with a name and a stack of 64 KiB between two unmapped guard pages. The compiler refuses a closure that borrows local variables, or that has a value which must stay in its thread. If there is not enough memory, the caller gets an error. `JoinHandle::join` waits for the end of the thread and returns the value of its closure.
- A scheduler that gives all ready threads their turns in a fixed order (round robin). The timer pauses a thread after two ticks, which is between about 10 and 20 ms, so a thread that never gives up the CPU core cannot stop the others. If the timer gives no interrupts, threads change only when one of them yields, waits or ends.
- Wait queues. A thread that waits for an event uses no CPU time until another thread or an interrupt handler wakes it. If all threads wait, the CPU core sleeps.
- `thread::sleep` lets a thread wait for at least the given time, while other threads run. If the timer gives no interrupts, a sleep never ends.
- `sync::Mutex`, a lock for work that takes long. A thread that finds it locked sleeps, and other threads run. Interrupts stay on while it is held. The thread that waited longest gets it next.
- Checks for mistakes with threads. A thread that yields, waits, sleeps, locks a mutex or ends while it holds a spin lock causes a panic report. So does yielding, waiting, sleeping or locking a mutex with interrupts off or in an interrupt handler, and locking a mutex twice in the same thread.
- An unmapped guard page below each of the stacks for double faults, non-maskable interrupts and machine checks. Before, a report that needed more than such a stack has would have overwritten other memory of the kernel. The overflow of an exception stack is now reported with the name of the stack. If a report is already running, that report ends early instead.
- Test kernels for threads, the context switch, preemption, wait queues, sleeping, the mutex and the exception stacks.
- A stress test in which many threads use memory, locks and wait queues at the same time. It also logs how much of their stacks the threads use, how long interrupts stay off, and how long a context switch takes.
- The documentation chapters Threads and Locks.

### Changed

- The kernel starts threads at boot, and logs that. It reads the keyboard in a thread of its own.
- `keyboard::read` lets other threads run while it waits, and panics if threads are not started. The keyboard setup lets other threads run too, if threads are started.
- After each log line, a thread lets the next one run, if it may wait. Two lines of different threads can have a different order on the serial port and on the screen.
- A panic report has one more line, with the number and the name of the thread that ran. If the stack of a thread overflows, the report says so.

## [0.3.0] - 2026-12-28

Memory management. Ferux hands out physical memory, runs on its own page tables, and has a kernel heap.

### Added

- A physical frame allocator. Each allocated frame has one owner and starts filled with zeros. When memory runs out, the caller gets an error. The boot log shows how much memory is free.
- Ferux's own page tables, in place of the bootloader's. They map only memory that Ferux uses. No page is both writable and executable, and the kernel's code and constants are read-only. Ferux checks the new tables before it switches to them, and stops with a panic report if a check fails or if the CPU does not have the memory protection that Ferux needs.
- Kernel memory: pages in a row for the kernel, even if their frames are not, with an optional unmapped guard page on each side. Freed pages are unmapped before their memory is used again.
- A kernel heap, so kernel code can use `Box`, `Vec` and `String`. If memory runs out, code can handle the error, or the kernel stops with a panic report. The heap reports how much memory it uses. The handlers of device interrupts must not use it, and an attempt causes a panic.
- Reuse of the memory that the bootloader used. The boot log shows how much it is.
- `paging::lookup` returns how an address is mapped: its physical address, access and caching type.
- `cargo xtask test --release` runs the tests in QEMU with release builds. CI runs them on Linux too.
- CI runs the unit tests under Miri, which finds undefined behavior, and checks the code documentation.
- `cargo xtask check-image` boots the release image from a USB drive too, not only from a CD. CI builds the image twice and checks that both files are the same.
- Test kernels for all of the memory features, for machine checks and for non-maskable interrupts, and a boot test on a CPU with every feature that QEMU has.
- The documentation chapter Kernel heap. The chapter Memory mappings is now the chapter Memory, and also describes the frame allocator, the page tables and kernel memory.

### Changed

- The kernel copies what the bootloader reported before it uses it. There is room for 1024 memory regions. A longer memory map stops the boot with a panic report.
- `paging::map_device_page` works only after the switch to Ferux's own page tables, and puts a guard page on each side of the device registers. It also refuses a page of the kernel image or of the framebuffer if the memory map does not list them.
- The kernel no longer builds with SSE turned on, because the exception and interrupt handlers do not save the SSE registers.
- The tests in QEMU check the order of the expected lines.
- The sign-off check covers merge commits too. It skips commits by Dependabot only in a pull request that Dependabot opened.
- Every commit on `main` gets a full CI run, also when another one follows quickly. The release workflow stops if CI has not passed on `main` for the commit of the tag.

### Fixed

- Only `ferux-core` can make requests to the bootloader. Before, a `static` with the right numbers in any crate was a request too, without any `unsafe` code, and the bootloader wrote into it. The `cargo xtask` commands that build the kernel now fail if the kernel file has such a request.
- A machine check ends in a panic report. Before, the machine stopped or reset without one. This has been tested only in QEMU. On real hardware, it also depends on the firmware.
- A panic report no longer has undefined behavior when the panic stops code that uses the serial port or the console, or when its message refers to a locked value.
- The kernel sends the last pixels of a panic report to the screen before the CPU halts. Without this, the end of the report could be missing on real hardware. The fix has not been tested there.
- A guard page has memory of its own. Before, it could share its memory with a constant, which was then unmapped too. The guard page below the kernel stack was not affected.
- Interrupts stay off in handlers and while a lock is held. `cpu::enable_interrupts` returns an error inside a handler, and `cpu::wait_for` no longer turns interrupts on while it holds a lock for its caller. A handler that returns without releasing its lock causes a panic, instead of a wait without end later.
- If the local APIC is in x2APIC mode, which Ferux does not support, the boot stops with a panic report that says so. Before, the kernel did not check the mode.
- If the timer gives no interrupts, the kernel logs a warning and finishes the boot without a keyboard. Before, nothing noticed this, and the time limits of the keyboard setup did not work.
- The keyboard works also if its controller does not pass its own tests. Some controllers fail them although the keyboard works. This has not been tested on real hardware.
- A key no longer stays held after bytes from the keyboard were dropped in the middle of a scan code.
- The self-test of the serial port waits until the test byte comes back. Before, it could report a real serial port as missing. Every wait for the port has a limit, so a broken serial port can delay the boot, but not stop it. This has not been tested on a real serial port.
- QEMU no longer changes the folder that `cargo xtask` boots the kernel from. Before, it could damage the files in it, and for some sizes of the kernel file the boot failed.
- A test in QEMU also fails if the machine resets shortly after the last expected line.
- The tests that boot the Ferux kernel itself use the kernel from the boot directory, and not a build with test features.
- The GDB command that `cargo xtask run --gdb` prints loads the kernel's symbols at the right address.
- `FERUX_OVMF` and `FERUX_QEMU` accept relative paths.
- The setup instructions name the linker and `curl`, which the build needs, and say how to add QEMU to the `PATH` on Windows.

## [0.2.0] - 2026-12-15

CPU setup and interrupts. Ferux catches and reports CPU exceptions, detects kernel stack overflows, and has its first two interrupt-driven devices: a timer and a PS/2 keyboard.

### Added

- Ferux's own GDT and TSS, with separate stacks for double faults, non-maskable interrupts and machine checks.
- An IDT, loaded early in the boot, that catches CPU exceptions. A fatal exception prints a panic report with the exception, its error code and all general-purpose registers. A breakpoint is logged, and the code continues. The machine check, the exception for a hardware error, is not turned on. Such an error can stop or reset the machine without a report.
- Checked page table edits: mapping a page of device registers as uncached memory, and unmapping a guard page.
- A 64 KiB kernel stack in the kernel image, with an unmapped guard page below it. A stack overflow is reported as such, instead of overwriting other memory.
- A timer tick of about 100 Hz from the PIT, through the legacy PICs and the local APIC, with a tick count and the uptime.
- PS/2 keyboard input with the US layout. The kernel logs each key press. Without a keyboard, it logs a warning and continues.
- Test kernels for all of these. The test runner can press keys and change the machine that QEMU emulates.
- The tests in QEMU also run on Windows in CI.
- The documentation chapters CPU setup, Memory mappings, Interrupts and timer, and Keyboard.

### Changed

- After the boot, the kernel waits for interrupts and key presses instead of halting.
- Interrupts are off while a spin lock is held, so an interrupt handler cannot wait forever for a lock that the interrupted code holds.
- Ferux builds with stable Rust 1.100.1 instead of a nightly toolchain.

## [0.1.0] - 2026-12-09

The first release. Ferux boots on x86-64 in QEMU with UEFI firmware, writes its log to the serial port and the screen, and halts.

### Added

- Boot through the Limine boot protocol, with the kernel entry point and the Limine requests in the trusted core `ferux-core`.
- A serial port driver and a kernel log with the levels `ERROR`, `WARN`, `INFO` and `DEBUG`. At boot, the kernel logs the bootloader, the screen and the memory map.
- A framebuffer text console that shows the kernel log on the screen, using the Spleen 8x16 font.
- Kernel panic reports on the serial port and the screen, with the message and the source location. A report also appears when the panic happens while the serial or console lock is held.
- The `cargo xtask` build tool. It downloads Limine and checks its SHA-256 checksums, builds the boot files, runs Ferux in QEMU, runs the tests in QEMU, and builds and checks the release image.
- Tests that boot the kernel and test kernels in QEMU and check their serial output.
- A UEFI ISO image for x86-64, built by the release workflow, booted in QEMU before release, and published with its SHA-256 checksum and a build provenance attestation.
- CI on every pull request: formatting, Clippy and unit tests on Linux and Windows, the boot files, the tests in QEMU, the release image, a count of `unsafe` code in the trusted core, a dependency check with cargo-deny, and the documentation build with a link check.
- A pull request check for the Developer Certificate of Origin sign-off, and size labels set from the number of changed lines.
- The technical documentation as an mdBook: architecture, building and running, boot and serial output, the framebuffer console, panic reports, testing and releases.
- The project files: license, notice, contributing guide, code of conduct, security policy, issue forms and the pull request template.

[Unreleased]: https://github.com/Diafyx/ferux/compare/v0.4.0...HEAD
[0.4.0]: https://github.com/Diafyx/ferux/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/Diafyx/ferux/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/Diafyx/ferux/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/Diafyx/ferux/releases/tag/v0.1.0
