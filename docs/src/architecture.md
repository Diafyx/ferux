# Architecture overview

This chapter describes the structure of Ferux and the rules that every part of it follows. Ferux is at an early stage, so the chapter grows as parts are added.

## Crates

The source is one Cargo workspace with three crates:

| Crate | Kind | Purpose |
|---|---|---|
| `kernel` | `no_std` binary for `x86_64-unknown-none`, and a library | The kernel. It boots, sets up its memory, writes its log to the serial port and the screen, starts the timer and the scheduler, and logs key presses. The library holds the console, its font, the log and the keyboard layout, so their unit tests run on the host. |
| `ferux-core` | `no_std` library | The trusted core, the only crate that may contain `unsafe` code. It has the entry point, the kernel stack, the Limine requests, the GDT, TSS and IDT, the CPU exception handlers, the PIC, local APIC and timer setup, the PS/2 keyboard driver, the frame allocator, the page tables, kernel memory, the kernel heap, threads and their scheduler, framebuffer access, port I/O, the serial driver, the spin locks, which turn interrupts off while they are held, and the support for panic reports. |
| `xtask` | Host program | The build tool, run with `cargo xtask`. It builds the boot files and the [release image](releases.md), runs Ferux in QEMU, and runs the [tests in QEMU](testing.md). |

`x86_64-unknown-none` is a built-in Rust target for 64-bit x86 code that runs without an operating system underneath. Code for this target has no standard library. It uses `core`, the part of the Rust library that needs no operating system, and can use `alloc`, the part that also needs a [heap](heap.md).

The kernel is `#![no_std]` and `#![no_main]`. It does not link the standard library, and it has no ordinary `main` function, because a bootloader starts it instead of an operating system. `ferux-core` and the kernel library are also `no_std`, except in host tests, which run on the standard test harness.

## The trusted core

Rust checks memory safety at compile time. A kernel also has to do things that the compiler cannot check, such as writing to hardware registers, changing page tables and handling interrupts. In Rust, such code is marked `unsafe`. Inside an `unsafe` block, the programmer is responsible for memory safety, not the compiler.

Ferux keeps all of that code in one crate, `ferux-core`, the trusted core. The trusted core wraps each `unsafe` operation in a safe interface. The kernel and every other crate use these interfaces and contain no `unsafe` code. This has three effects:

- A memory safety bug in Ferux's own code can only come from the trusted core. Reviewers know where to look.
- The amount of `unsafe` code is measured, so it grows only with a reason.
- The parts of the trusted core that matter most, such as page tables and memory allocation, can be formally verified over time.

The rest of Ferux can grow as large as a general-purpose operating system needs. Only the trusted core is kept small, because a small trusted core is easier to review and to prove correct.

The rules cover Ferux's own code. Dependencies and the Rust compiler are trusted as well, which is one reason why a new dependency needs agreement first.

## Rules for `unsafe` code

1. `unsafe` code is allowed only in `ferux-core`. This includes `unsafe` attributes. For example, an entry point that the bootloader calls by name needs `#[unsafe(no_mangle)]`, so `ferux-core` provides it as the macro `entry_point!`. A macro from `ferux-core` can place `unsafe` code into another crate, so every macro it exports is reviewed as trusted code. See [The entry point](boot.md#the-entry-point).
2. Every `unsafe` block has a `// SAFETY:` comment directly above it. The comment states which conditions the block relies on and why they hold.
3. Every `unsafe fn` has a `# Safety` section in its documentation. The section lists what the caller must guarantee.
4. `unsafe` blocks are as small as possible and are exposed through safe functions.
5. A pull request that adds or changes `unsafe` code says so and explains why safe code is not enough.

For example:

```rust,ignore
// SAFETY: 0x3F8 is the I/O port of the COM1 16550 UART, and the caller holds
// the serial lock, so no other code accesses the port at the same time.
unsafe { port.write(byte) };
```

## How the rules are enforced

The compiler checks the first rule on every build. Clippy checks the second, and the third for public functions, and CI runs Clippy on every pull request. The lints are set in the root `Cargo.toml` for the whole workspace. `ferux-core` has its own copy of the lints in its `Cargo.toml`, without the `unsafe_code` rule.

| Lint | Level | Effect |
|---|---|---|
| `unsafe_code` | `forbid` | Any `unsafe` code outside `ferux-core` fails to compile. `forbid` cannot be turned off inside the crate. |
| `unsafe_op_in_unsafe_fn` | `deny` | An `unsafe` operation inside an `unsafe fn` still needs its own `unsafe` block, and therefore its own `// SAFETY:` comment. |
| `clippy::undocumented_unsafe_blocks` | `deny` | An `unsafe` block without a `// SAFETY:` comment fails Clippy. |
| `clippy::missing_safety_doc` | `deny` | A public `unsafe fn` without a `# Safety` section fails Clippy. |

`kernel` and `xtask` also state `#![forbid(unsafe_code)]` in their source, so the rule is visible where the code is.

CI also counts the `unsafe` blocks, functions, implementations, traits, `extern` blocks and attributes, and the blocks of inline assembly, in `ferux-core` on every pull request. It shows the counts in the summary of the `Unsafe count` job.

## Locks and interrupts

An interrupt can stop the code on a CPU core at any instruction and run a handler. If that code holds a lock and the handler tries to take the same lock, the handler waits forever: the code that would release the lock cannot run until the handler returns.

So every lock in Ferux follows one rule: **while a lock is held, interrupts are off on that CPU core.** `ferux_core::sync::SpinLock` does this by itself:

1. `lock()` turns interrupts off, then waits for the lock and takes it.
2. Dropping the guard releases the lock, then turns interrupts back on, but only if no other lock is held and they were on before the first lock was taken.

The guards are counted, so locks can be released in any order. Interrupts stay off until the last one is released. `ferux_core::cpu::without_interrupts(f)` runs `f` with interrupts off and counts as a guard in the same way. So does `cpu::wait_for(ready)` while it calls `ready`. If `ready` returns a lock guard, interrupts stay off until that lock is released.

`ferux_core::cpu::enable_interrupts` turns interrupts on. It is refused:

- if the IDT is not loaded yet, because the first interrupt would reset the CPU core;
- while a lock is held or `without_interrupts` is running, because that would break the rule above;
- inside an interrupt or exception handler, because each new interrupt could start another handler on top of it, until the stack overflows.

To know the last case, the code that every handler runs through counts the handlers that are running. The interrupt flag and the count of guards cannot tell a handler from normal code that holds a lock. `cpu::interrupts_enabled` reports the current state of the flag.

The same code checks that a handler releases every lock that it takes. A handler can keep one, for example if it passes the guard to `mem::forget`. The next code that needs this lock would wait forever, so the kernel panics as soon as the handler returns.

`ferux_core::cpu::may_wait` says whether the running code may wait for something that other code or an interrupt has to do. It may if interrupts are on and no guard exists. So the answer is no while a lock is held, inside `without_interrupts`, and inside a handler. `cpu::wait_for`, `thread::yield_now`, `thread::sleep`, `WaitQueue::wait_until` and `JoinHandle::join` panic if the answer is no.

A lock guard must be dropped by the thread that took the lock, so it is neither `Send` nor `Sync`.

### What belongs to the CPU core and what to a thread

`ferux-core/src/cpu/interrupts.rs` keeps four values about interrupts in one structure. [Threads](threads.md) take turns on the CPU core, so it matters which value stays with the core and which one goes with the thread:

| Value | Belongs to |
|---|---|
| The number of guards | The CPU core. A thread is only paused with exactly one guard, the one of the pause itself, so the number is the same for the next thread. |
| Whether interrupts were on before the first guard | The thread. Its guard turns interrupts back on when the thread continues, so the thread needs its own value then. |
| The number of running handlers | The CPU core |
| The number of running handlers for device interrupts | The CPU core. The [heap](heap.md#rules-for-code-that-allocates) uses it. |

An interrupt can [pause a thread](threads.md#when-a-turn-is-over) at one place only: at the end of a device interrupt, after the interrupt controller got its end-of-interrupt and after the handler stopped counting as running. The interrupted code had interrupts on, so it holds no lock there. An exception never gets to this place, because it can stop code that holds a lock. The kernel checks there that no lock is held and that no handler counts as running, and panics otherwise.

Once Ferux starts other cores, each core needs its own copy of the structure.

A [panic report](panics.md) turns interrupts off first and creates one guard that it never drops, so interrupts stay off until the CPU core halts. The serial port and the console have a `PanicLock`, a spin lock that follows the same rule. A panic report can use its value even while the lock is held, also after a CPU exception, which can happen while interrupts are off. So the value must be `Sync`, see [Exceptions in the middle of a change](panics.md#exceptions-in-the-middle-of-a-change).
