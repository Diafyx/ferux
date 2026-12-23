# Panic reports

A *panic* is how Rust code stops when it finds a bug, for example an index outside an array or an `unwrap` on `None`. In Ferux, a panic stops the kernel and prints a report.

## What a report shows

The report goes to the serial port, and in red to the screen:

```text
KERNEL PANIC: index out of bounds: the len is 3 but the index is 5
  at kernel/src/main.rs:42:13
```

- The first line has the panic message.
- The second line has the source file, line and column where the panic happened.

The report starts on a new line, because the panic may have stopped a log line in the middle. After the report, the CPU core halts for good. QEMU keeps running, so the report stays visible.

Before the CPU core halts, `cpu::halt_forever` runs the `sfence` instruction. The CPU may collect writes to the framebuffer in a buffer of its own and send them later, and `sfence` makes it send them. Without it, the end of the report could be missing from the screen.

A panic report has no stack trace yet.

A fatal CPU exception, such as a page fault, also ends in a panic. Its message has the exception and the saved CPU registers, see [Exception reports](cpu.md#exception-reports).

## Panics while a lock is held

The serial port and the console each have a lock, so lines from different callers do not mix. A panic can happen while one of these locks is held, for example inside the log code. Waiting for that lock would hang forever, and no report would appear.

So the panic handler takes over the locks. `ferux_core::panic::report_and_halt` runs the report and makes this sound:

- It disables interrupts, so nothing else runs on this CPU core. Releasing a taken-over lock does not turn them back on (see [Locks and interrupts](architecture.md#locks-and-interrupts)). Ferux runs on one core for now. Before Ferux starts other cores, it must stop them here first.
- It never returns. The code that panicked, and the lock it held, never runs again.
- The report is a plain function, not a closure, so it cannot carry a lock guard in from outside.
- While the report runs, a normal `lock()` halts instead of taking a lock. The report takes locks with `SpinLock::lock_in_panic`, which needs a `PanicToken`. Only `report_and_halt` creates one, and the guard borrows it, so there is at most one taken-over guard at a time.

The value behind a taken-over lock may be in the middle of a change. If the report itself panics, for example because the console was left in a bad state, the second panic halts at once without a report. The report is written to the serial port first, so it most likely gets out there even if the screen fails.
