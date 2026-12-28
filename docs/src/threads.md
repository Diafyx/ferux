# Threads

A *thread* is a piece of code that has its own stack, so it can be paused and continued later. Several threads take turns on the CPU core. So the kernel can do several things side by side, although only one of them runs at any moment. The *scheduler* decides which one is next. The code is in `ferux-core/src/thread/`.

For now, a thread gives up the CPU core only by itself. The timer does not pause it. A thread that never gives up the CPU core keeps all others from running, also while the core sleeps in `cpu::wait_for`.

## Using threads

`thread::init` starts threads. The kernel calls it once at boot, after it has switched to its own page tables. The code that runs becomes the thread `main`, with the number 0. It keeps the [kernel stack](cpu.md#the-kernel-stack) and never ends. A second call is an error, and so is a call before the switch of the page tables, on another stack than the kernel stack, or without enough memory. Without this call, nothing changes: a kernel that does not need threads works as before.

| Function | What it does |
|---|---|
| `thread::spawn(name, closure)` | Starts a thread that runs the closure, and returns its number. |
| `thread::yield_now()` | Lets the next thread run. Returns when it is the turn of this thread again, or at once if no other thread is ready. |
| `thread::current()` | Returns the number and the name of the running thread. In an interrupt handler, this is the thread that was interrupted. |

```rust,ignore
use ferux_core::thread;

let number = 42;
thread::spawn("answer", move || info!("the answer is {number}"))?;
thread::yield_now();
```

A new thread starts with interrupts on. Its name is copied, up to 32 bytes. A longer name is cut after the last whole character that fits. Its number is never used again, also not after the thread has ended.

`spawn` returns an error if threads are not started or if there is not enough memory. Then the closure is dropped, everything that was allocated for the thread is given back, and the kernel goes on.

### Which closures a thread can run

The closure and its values move to another thread, and the code that calls `spawn` may end before the new thread does. So the compiler refuses a closure that:

- has a value that must stay in its thread. In Rust, such a type is not `Send`. Examples are an `Rc` and the guard of a lock;
- borrows a local variable. In Rust, the closure is not `'static` then. `move` gives it the values themselves.

### When a thread may yield

`yield_now` panics if a lock is held, if interrupts are off, and inside a handler, because then `cpu::may_wait` is false (see [Locks and interrupts](architecture.md#locks-and-interrupts)). Another thread could otherwise wait for a lock forever, because the thread that holds it is paused. The check does not depend on whether another thread is ready. So a mistake shows up in the first test, and not only when many threads run.

## The order of the threads

A thread is in one of these states:

| State | Meaning | What comes next |
|---|---|---|
| Ready | It waits for its turn. | The scheduler picks it: running |
| Running | The CPU core runs it. There is exactly one such thread. | It yields: ready. Its closure returns: finished |
| Finished | It has ended, but its memory is not free yet. | The next `spawn` frees it. |

All ready threads are in one line. A thread that becomes ready goes to the end, and the scheduler always takes the first one. This is called *round robin*. With `n` threads that are ready or running, a thread waits for at most `n - 1` turns of others, so none is forgotten. There are no priorities.

The threads are in one table, and each has a slot there. The line of ready threads and that of finished ones need no memory of their own, because each slot has the number of the next one. So a thread can move from one line to another without the heap. Only `init` and `spawn` allocate. A slot is used again after its thread has been freed.

The table is in `table.rs`, which forbids `unsafe` code. A mistake there can give a wrong order or a panic, but no access to wrong memory. `scheduler.rs` connects the table with the memory of the threads and has the `unsafe` code.

One lock protects the table. It is released before each switch, but interrupts stay off until the switch is done. So nothing can happen in between on one CPU core. With several cores, this will not be enough: another core could continue a thread before the first one has left its stack.

## The end of a thread

A thread ends when its closure returns. Nothing can end it from outside, because its locks would stay locked and its values would not be cleaned up.

A thread cannot free the stack that it stands on. So its end has two parts:

1. The closure returns, and its values are dropped. The thread turns interrupts off, goes into the line of finished threads, and switches to the next thread. It is never picked again.
2. The next `spawn` frees the memory of all finished threads, before it allocates anything. By then, the CPU core runs another thread, so it has left the old stack.

If no thread is started any more, the memory of the last finished threads stays in use. This is never more than what they used while they were running.

A thread that ends while it still holds a lock causes a panic. This can happen if the closure passes the guard to `mem::forget`. A thread may end with interrupts off. The next thread has its own state and gets it back.

The code that ends a thread never returns. So Rust would treat a reference in one of its functions as in use for good, also after the memory behind it is free. The scheduler therefore has only raw pointers at a switch, and uses none of them afterwards.

## Panics in a thread

A panic in any thread stops the whole kernel. The [report](panics.md) has a line with the number and the name of that thread. The report cannot take the lock of the table, because the code that panicked may hold it. So the address of the running thread is also in an atomic value of its own, and the name and the number in its record never change.

This value changes right before a switch. An exception after the change and before the switch would be reported with the name of the next thread.

## Stacks

A function keeps its local variables and its return address on the stack. Two pieces of code that take turns must therefore have two stacks.

The stack of a thread is 64 KiB of [kernel memory](memory.md#kernel-memory), the same size as the [kernel stack](cpu.md#the-kernel-stack). It has an unmapped guard page on each side. An overflow touches the lower one and ends in a double fault report:

```text
KERNEL PANIC: CPU exception: double fault (vector 8), error code 0x0
  thread stack overflow: CR2 is in the guard page
  CR2=0xffffff0000012ff8
  ...
  in thread 2 "deep"
```

A stack has one owner, the record of its thread. Dropping the owner gives the memory back.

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

## Testing

| Test kernel | Checks |
|---|---|
| `threads` | Starting threads twice, starting them before the switch of the page tables, and `spawn` before that are errors. Four threads take turns, and the order is the same in every round. Each thread sees its own number and name, and a name that is too long is cut between two characters. Closures are dropped once. A thread can start another one, and can end with interrupts off. `yield_now` returns if there is only the main thread. At the end, a breakpoint function yields, which must panic. The timer is off, so the order is the same in every run. |
| `thread_ticks` | Three threads yield all the time while 20 timer ticks arrive. Each thread keeps its values, and interrupts are on after every switch. |
| `thread_memory` | Threads start while almost no memory is free, with one more free frame for each try. Every failed start drops the closure and gives all memory back. Then 1,000 threads start and end in groups of 20. Each one keeps the values on its stack, and after the last group as many frames are free as after the first one. The next `spawn` frees the stacks of the threads that have ended. |
| `yield_with_lock`, `thread_end_with_lock` | A thread that yields with a lock held, or ends with one, causes a panic report with its name. |
| `thread_stack_overflow` | A function that calls itself without end in a thread gives a double fault report. It says that the stack of a thread overflowed, and has the name of that thread. |
| `context_switch` | 10,000 switches to a second stack and back. Before each one, the six registers get new values, and after it every one must have its value, on both stacks. RSP + 8 is a multiple of 16 at the first instruction of the function given to the new stack. Then code on both stacks takes turns, with interrupts on in one and off in the other, and each has its own state after every switch. On the new stack, a lock can be taken and released, timer ticks arrive, and a breakpoint returns. The stack has a guard page on each side, its memory is free again at the end, and a stack without memory is an error. At the end, a breakpoint function tries to switch, which must panic. |

`context_switch` has no scheduler. It uses `ferux_core::thread::switch_test`, which the Cargo feature `thread-tests` turns on.

Unit tests check the table of threads: the order, that a thread waits for one turn of each thread ahead of it, and that slots are used again but numbers are not. One test makes about 20,000 steps in an order that looks random but is the same in every run, and compares the table with plain lists after each one. Other unit tests check that a closure is run or dropped exactly once, how names are cut, the first contents of a stack, that paused code continues only once, and the saved interrupt state. All of them also run [under Miri](testing.md#unit-tests-under-miri), one with fewer steps. Another unit test runs the switch itself on the host and compares the registers. Miri cannot run it, because it is assembly.

The examples in the code documentation of `spawn` check that a closure with an `Rc`, with the guard of a lock or with a borrowed variable does not compile.
