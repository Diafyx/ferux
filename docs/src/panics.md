# Panic reports

A *panic* is how Rust code stops when it finds a bug, for example an index outside an array or an `unwrap` on `None`. In Ferux, a panic stops the kernel and prints a report.

## What a report shows

The report goes to the serial port, and in red to the screen:

```text
KERNEL PANIC: index out of bounds: the len is 3 but the index is 5
  at kernel/src/main.rs:42:13
  in thread 0 "main"
```

- The first line has the panic message.
- The second line has the source file, line and column where the panic happened.
- The last line has the number and the name of the [thread](threads.md) that ran. It is missing if the kernel has not started threads yet. A panic in an interrupt handler shows the thread that was interrupted. Special characters in the name are escaped, so the name stays on this line.

A panic in any thread stops the whole kernel. The kernel is built without *unwinding*, so nothing would drop the values of the thread: its locks would stay locked, and its data could be half changed.

The report starts on a new line, because the panic may have stopped a log line in the middle. After the report, the CPU core halts for good. QEMU keeps running, so the report stays visible.

Before the CPU core halts, `cpu::halt_forever` runs the `sfence` instruction. The CPU may collect writes to the framebuffer in a buffer of its own and send them later, and `sfence` makes it send them. Without it, the end of the report could be missing from the screen.

A panic report has no stack trace yet.

A failed allocation also ends in a panic, if the code that asked has no way to handle it. See [Running out of memory](heap.md#running-out-of-memory).

A fatal CPU exception, such as a page fault, also ends in a panic. Its message has the exception and the saved CPU registers, see [Exception reports](cpu.md#exception-reports).

## Panics during a report

If a second panic happens while a report is running, the CPU core halts at once, without a second report. Otherwise a mistake in the report code could cause panics without end. So the first report can end in the middle.

One possible reason is the size of the stack. A report about a double fault, a non-maskable interrupt or a machine check runs on a stack of 16 KiB. If it needs more, it touches the [guard page](cpu.md#when-an-exception-stack-overflows) below that stack, which causes a second panic.

## Panics while a lock is held

The serial port and the console each have a lock, so lines from different callers do not mix. A panic can happen while one of these locks is held, for example inside the log code. Waiting for that lock would hang forever, and no report would appear.

So the report uses the serial port and the console without taking their locks. The code that holds a lock never runs again, but it still has references to the locked value. The panic message can have one too, because it is formatted only while the report runs: `panic!("{x}")` keeps a reference to `x`, and `x` can even own a lock guard. In Rust, a value that is reached through one `&mut` reference must not be used through any other. If the report made its own `&mut` reference, that would be undefined behavior.

The two locks are therefore of the type `ferux_core::sync::PanicLock`, which never gives out a `&mut` reference:

- `lock()` works like the lock of a `SpinLock`, but the guard gives only a shared `&` reference. Any number of those may exist at the same time.
- `get_in_panic()` returns a shared reference whether the lock is held or not. It needs a `PanicToken`, which only `ferux_core::panic::report_and_halt` creates.

A `SpinLock` does give out `&mut` references, so a report cannot use its value. While the report runs, taking any lock halts the CPU core.

`report_and_halt` disables interrupts for good, so nothing else runs on this CPU core, also no other thread, and no other output gets into the report. Even if the message drops a lock guard, interrupts stay off (see [Locks and interrupts](architecture.md#locks-and-interrupts)). Ferux runs on one core for now. Before Ferux starts other cores, it must stop them here first.

## Exceptions in the middle of a change

A CPU exception can stop the code between any two instructions, also in the middle of a change to a locked value. Turning interrupts off does not prevent that. The report then uses the value while the change is half done. If the value were a string reference that is stored as an address and a length, the report could find the new address with the old length and read memory outside the string.

Rust treats the report in this case like a second thread: if it uses memory that the stopped code was changing, and one of the two accesses is not atomic, that is a data race, which is undefined behavior. This is true even for a single number.

So the value of a `PanicLock` must be `Sync`, the Rust trait for values that several threads can use at the same time. The compiler checks this. A `Cell` is not `Sync`, so it does not compile in a `PanicLock`. The outputs of the report use these types instead:

| Value | Type |
|---|---|
| The cursor and the text color of the console, whether the serial port works, and whether it is stuck | Atomic numbers and atomic flags |
| The pixels | `framebuffer::Pixels`. Every access is atomic for each byte. |
| The console, which only exists once the screen is set up | `sync::SetOnce`. It has no value until it is completely written. |

Values that belong together may still not match, for example the row and the column of the cursor. That is safe, and the report can deal with it: a wrong cursor only puts the text in the wrong place. If the report itself panics, the [second panic](#panics-during-a-report) halts at once without a report. The report is written to the serial port first, so it most likely gets out there even if the screen fails.

## Testing

| Test kernel | Checks |
|---|---|
| `panic` | A panic prints its message and location. |
| `panic_serial_lock`, `panic_console_lock` | A panic while the serial or the console lock is held still prints the report. The second one also checks that the report on the screen finishes. |
| `panic_message_guard` | The panic message owns the guard of a lock whose value the report changes. The message shows the new value, and interrupts stay off when it drops the guard. |

The test kernels of the [threads](threads.md#testing) check that a report has the name of the right thread.

Unit tests use the value of a `PanicLock` during a report while the code that panicked still has a reference to it, write to the console while another write is not finished, and change the pixels from two threads at once. They also run [under Miri](testing.md#unit-tests-under-miri), which stops with an error if two references or two threads break the rules above. The examples in the code documentation of `PanicLock` check that a `Cell` and a change through a `&mut` reference do not compile.
