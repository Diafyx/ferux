# Introduction

Ferux is a general-purpose operating system written in Rust, engineered for safety and correctness. This book is its technical documentation. It explains how Ferux is designed, how its parts work, and why.

> [!NOTE]
> Ferux is pre-alpha. It boots on x86-64 in QEMU, runs on its own page tables, has a kernel heap, writes a log to the serial port and the screen, starts a timer and a scheduler for kernel threads, and logs the keys typed on a PS/2 keyboard. This book describes only what exists today.

## Chapters

- [Architecture overview](architecture.md) describes the crates, the trusted core and the rules for `unsafe` code.
- [Building and running](building.md) describes the toolchain, the build, the checks and how to build this book.
- [Boot and serial output](boot.md) describes how Limine starts the kernel and how the kernel log works.
- [CPU setup](cpu.md) describes the GDT, the TSS, the IDT, the kernel stack and its guard page, and how CPU exceptions are caught and reported.
- [Memory](memory.md) describes the frame allocator, the page tables, kernel memory, and how Ferux maps device registers and unmaps guard pages.
- [Kernel heap](heap.md) describes the memory allocator behind `Box`, `Vec` and `String` in the kernel, and the rules for code that allocates.
- [User mode](user-mode.md) describes how the code of a program runs with few rights, and how the CPU comes back to the kernel.
- [System calls](system-calls.md) describes how a program asks the kernel for something, with a table of all calls and errors.
- [Interrupts and timer](interrupts.md) describes how hardware interrupts reach Ferux through the legacy PICs and the local APIC, and the timer tick.
- [Threads](threads.md) describes how several pieces of kernel code take turns on the CPU core: how threads start, wait and end, their order, their stacks and the context switch.
- [Locks](locks.md) describes the spin lock and the mutex, when to use which, and the rule for locks and interrupts.
- [Program files](program-files.md) describes what the file of a program must look like, and how Ferux checks it.
- [Keyboard](keyboard.md) describes the PS/2 keyboard driver and how scan codes become key events.
- [Framebuffer console](console.md) describes how the log is drawn on the screen.
- [Panic reports](panics.md) describes what happens when the kernel panics.
- [Testing](testing.md) describes the unit tests and the tests that boot Ferux in QEMU.
- [Releases](releases.md) describes the release image, how to verify it, and how a release is made.

## The book and the API documentation

Each crate also has API documentation, generated from its source code by rustdoc. The API documentation describes single functions and types. This book describes the design as a whole: what each part is for and how the parts fit together.

## Keeping the book current

A pull request that adds or changes a feature updates the matching chapter in the same pull request. The source of this book is in `docs/src` in the [repository](https://github.com/Diafyx/ferux). CI builds the book on every pull request and fails if an internal link is broken.

See the [contributing guide](https://github.com/Diafyx/ferux/blob/main/CONTRIBUTING.md) for how changes are proposed and reviewed.
