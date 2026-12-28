# Threads

A *thread* is a piece of code that has its own stack, so it can be paused and continued later. This chapter describes the parts that exist so far: the stacks of threads, the *context switch*, which pauses one piece of code and continues another one, and the bookkeeping that decides the order of the threads. The code is in `ferux-core/src/thread/`.

There is no scheduler yet, which would connect these parts, and the kernel does not start any threads. So all of them are private to the trusted core, and they are built only for tests.

## Stacks

A function keeps its local variables and its return address on the stack. Two pieces of code that take turns must therefore have two stacks.

The stack of a thread is 64 KiB of [kernel memory](memory.md#kernel-memory), the same size as the [kernel stack](cpu.md#the-kernel-stack). It has an unmapped guard page on each side. An overflow touches the lower one and ends in a double fault report, with an address in the guard page in CR2. The report does not name the overflow yet, as it does for the kernel stack.

A stack has one owner. Dropping the owner gives the memory back. If there is no memory for a new stack, the caller gets an error.

## The context switch

For the code that is paused, the switch looks like a function call that takes long to return. The [System V calling convention](https://gitlab.com/x86-psABIs/x86-64-ABI) says which registers a function must keep for its caller. The compiler expects all others to change, and has saved the ones that it still needs. So the switch only has to save a few:

1. The `call` of the switch pushes the return address.
2. The switch pushes RBX, RBP and R12 to R15 on the stack of the running code.
3. It stores the stack pointer of the running code in memory.
4. It loads the stack pointer of the other code. From here on, the CPU core uses the other stack.
5. It takes the six registers of the other code from that stack.
6. `ret` takes the return address from there, and returns to where the other code once called the switch.

The switch is a *naked function*: the compiler adds no code to it, so the source shows every instruction that runs between the two stacks.

| State of the CPU | Saved | Reason |
|---|---|---|
| RBX, RBP, R12 to R15 | On the stack | A function must keep them. |
| The stack pointer, RSP | In memory | It leads to everything else. |
| The instruction pointer, RIP | On the stack, by the `call` | It is the return address. |
| RAX, RCX, RDX, RSI, RDI, R8 to R11 | No | They may change in every call. If an interrupt stopped the code, they are in its [frame](cpu.md#entry-stubs). |
| The interrupt flag | In Rust, see [below](#interrupts-during-a-switch) | Interrupts are off during a switch. |
| The direction flag | No | It is clear at every call and return. |
| The other flags | No | They may change in every call. |
| MXCSR and the control word of the x87 unit | No | A function must keep them, but nothing in the kernel changes them. |
| The SSE, AVX and x87 registers | No | The kernel is built without them. Programs in user mode will need them. |
| CS, SS, DS, ES, FS, GS, CR3 and the TSS | No | They are the same for all kernel code. |
| The shadow stack pointer | No | The CPU feature behind it is off. |

### A new stack

New code was never paused, so there is nothing to continue. Its stack gets the same contents as if it had been paused: zeros for five of the registers, the address of the function to run in the place of RBX, and the address of a short *start routine* as the return address.

The `ret` of the first switch leads to the start routine. It is written in assembly, because of one rule of the calling convention: before a `call`, the stack pointer must be a multiple of 16. After the `ret`, the stack pointer is the end of the stack, which is a multiple of 4096. So the start routine can use `call`. If the `ret` led to a Rust function directly, the stack would be off by 8 bytes in all of its code.

### Interrupts during a switch

Interrupts are off during a switch. The code that switches holds one interrupt guard, as described in [Locks and interrupts](architecture.md#locks-and-interrupts). The switch panics if there is a second guard, because then the code holds a lock, and nobody could release it while the code is paused. It also panics inside an interrupt or exception handler. A handler would stay counted as running while other code runs. Some handlers also run on an [IST stack](cpu.md#the-task-state-segment-and-the-ist-stacks), which the next exception would overwrite.

- **The number of guards** is 1 before the switch and stays 1. The paused code has its guard on its own stack, and so has the code that continues.
- **Whether interrupts were on before the guard** belongs to the code. The switch keeps it in a local variable, on the stack of the paused code, and puts it back when that code continues. Without this, code that had interrupts on could continue after code that had them off, and they would then stay off for good.
- **New code** has no guard on its stack and no such variable. So it takes over the guard that the paused code has left in the count, with "interrupts were on" as its state, and gives it up. It starts with interrupts on.

### Rules

The switch is an `unsafe` function. The code that calls it has to make sure that:

- the paused code continues only once. Ferux takes the saved stack pointer out of memory when it continues the code, and panics if there is none;
- a stack is not freed or changed while code on it is paused;
- the stack of the other code has a guard page below it, or is large enough for everything that runs on it, also for interrupt handlers;
- the code that switches has no reference to a value that other code changes in between;
- the IDT is loaded before new code runs, because that code starts with interrupts on.

With several CPU cores, a second core must not continue code before the first core has left its stack. Ferux runs on one core for now.

## The order of the threads

A thread will be in one of these states:

| State | Meaning | What comes next |
|---|---|---|
| Ready | It waits for its turn. | The scheduler picks it: running |
| Running | The CPU core runs it. There is exactly one such thread. | It gives up the CPU core: ready. It ends: finished |
| Finished | It has ended, but its memory is not free yet. | Its memory is freed. |

All ready threads are in one line. A thread that becomes ready goes to the end, and the first one is always next. This is called *round robin*. With `n` threads that are ready or running, a thread waits for at most `n - 1` turns of others, so none is forgotten. There are no priorities.

The threads are in one table, and each has a slot there. The line of ready threads and that of finished ones need no memory of their own, because each slot has the number of the next one. So a thread can move from one line to another without the heap. A slot is used again after its thread has been freed, but the number of a thread is never used again.

The table is in `table.rs`, which forbids `unsafe` code. A mistake there can give a wrong order or a panic, but no access to wrong memory.

## Testing

The test kernels use `ferux_core::thread::switch_test`, which the Cargo feature `thread-tests` turns on.

| Test kernel | Checks |
|---|---|
| `context_switch` | 10,000 switches to a second stack and back. Before each one, the six registers get new values, and after it every one must have its value, on both stacks. RSP + 8 is a multiple of 16 at the first instruction of the function given to the new stack. Then code on both stacks takes turns, with interrupts on in one and off in the other, and each has its own state after every switch. On the new stack, a lock can be taken and released, timer ticks arrive, and a breakpoint returns. The stack has a guard page on each side, its memory is free again at the end, and a stack without memory is an error. At the end, a breakpoint function tries to switch, which must panic. |
| `thread_stack_overflow` | A function that calls itself without end on a second stack gives a double fault report with an address in the guard page of that stack. |

Unit tests check the table of threads: the order, that a thread waits for one turn of each thread ahead of it, and that slots are used again but numbers are not. One test makes about 20,000 steps in an order that looks random but is the same in every run, and compares the table with plain lists after each one. Other unit tests check that a closure is run or dropped exactly once, how names are cut, the first contents of a stack, that paused code continues only once, and the saved interrupt state. All of them also run [under Miri](testing.md#unit-tests-under-miri), one with fewer steps. Another unit test runs the switch itself on the host and compares the registers. Miri cannot run it, because it is assembly.
