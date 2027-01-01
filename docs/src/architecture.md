# Architecture overview

This chapter describes the structure of Ferux and the rules that every part of it follows. Ferux is at an early stage, so the chapter grows as parts are added.

## Crates

The source is one Cargo workspace with four crates:

| Crate | Kind | Purpose |
|---|---|---|
| `kernel` | `no_std` binary for `x86_64-unknown-none`, and a library | The kernel. It boots, sets up its memory, writes its log to the serial port and the screen, starts the timer and the scheduler, and logs key presses. The library holds the console, its font, the log, the keyboard layout, the check of program files and the system calls, so their unit tests run on the host. |
| `ferux-core` | `no_std` library | The trusted core, the only crate that may contain `unsafe` code. It has the entry point, the kernel stack, the Limine requests, the GDT, TSS and IDT, the CPU exception handlers, the PIC, local APIC and timer setup, the PS/2 keyboard driver, the frame allocator, the page tables, kernel memory, the kernel heap, the way into user mode and back, threads and their scheduler, framebuffer access, port I/O, the serial driver, the [locks](locks.md), and the support for panic reports. |
| `ferux-abi` | `no_std` library | The numbers of the [system calls](system-calls.md) and of their errors. The kernel uses it, and programs will use it too, so both always have the same numbers. It has no dependencies. |
| `xtask` | Host program | The build tool, run with `cargo xtask`. It builds the boot files and the [release image](releases.md), runs Ferux in QEMU, and runs the [tests in QEMU](testing.md). |

`x86_64-unknown-none` is a built-in Rust target for 64-bit x86 code that runs without an operating system underneath. Code for this target has no standard library. It uses `core`, the part of the Rust library that needs no operating system, and can use `alloc`, the part that also needs a [heap](heap.md).

The kernel is `#![no_std]` and `#![no_main]`. It does not link the standard library, and it has no ordinary `main` function, because a bootloader starts it instead of an operating system. `ferux-core`, `ferux-abi` and the kernel library are also `no_std`, except in host tests, which run on the standard test harness.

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

`kernel`, `ferux-abi` and `xtask` also state `#![forbid(unsafe_code)]` in their source, so the rule is visible where the code is.

CI also counts the `unsafe` blocks, functions, implementations, traits, `extern` blocks and attributes, and the blocks of inline assembly, in `ferux-core` on every pull request. It shows the counts in the summary of the `Unsafe count` job.

## Locks

Code shares data through locks. The chapter [Locks](locks.md) has the rules for them, also for code that interrupts can stop.
