# Threads

A *thread* is a piece of code that has its own stack, so it can be paused and continued later. Several threads take turns on the CPU core. So the kernel can do several things side by side, although only one of them runs at any moment. The *scheduler* decides which one is next. The code is in `ferux-core/src/thread/`.

A thread can give up the CPU core by itself. If it does not, the [timer](#when-a-turn-is-over) pauses it after its turn. So no thread can keep the others from running for good, unless it turns interrupts off or the timer gives no interrupts. A thread that [waits for an event](#waiting-for-an-event) gets no turn until it is woken.

## Using threads

`thread::init` starts threads. The kernel calls it once at boot, after it has switched to its own page tables. The code that runs becomes the thread `main`, with the number 0. It keeps the [kernel stack](cpu.md#the-kernel-stack) and never ends. A second call is an error, and so is a call before the switch of the page tables, on another stack than the kernel stack, or without enough memory. From then on, the timer can pause the thread between any two instructions, unless interrupts are off. Without this call, nothing changes: a kernel that does not need threads works as before. The call also adds the [idle thread](#the-idle-thread), with the number 1.

| Function | What it does |
|---|---|
| `thread::spawn(name, closure)` | Starts a thread that runs the closure, and returns a `JoinHandle`. |
| `JoinHandle::join()` | Lets other threads run until the thread has ended, and returns the value of its closure. See [Waiting for the end of a thread](#waiting-for-the-end-of-a-thread). |
| `JoinHandle::number()` | Returns the number of the thread. |
| `thread::yield_now()` | Lets the next thread run. Returns when it is the turn of this thread again, or at once if no other thread is ready. |
| `WaitQueue::wait_until(check)` | Lets other threads run until `check` returns a value. See [Waiting for an event](#waiting-for-an-event). |
| `thread::sleep(duration)` | Lets other threads run for at least this time. See [Sleeping](#sleeping). |
| `thread::wait_forever()` | Lets other threads run, for good. |
| `thread::current()` | Returns the number and the name of the running thread. In an interrupt handler, this is the thread that was interrupted. |

```rust,ignore
use ferux_core::thread;

let number = 6;
let handle = thread::spawn("answer", move || number * 7)?;
info!("the answer is {}", handle.join());
```

A new thread starts with interrupts on. If the timer pauses the thread that calls `spawn`, the new one can run, and even end, before `spawn` returns. Its name is copied, up to 32 bytes. A longer name is cut after the last whole character that fits. Its number is never used again, also not after the thread has ended.

`spawn` returns an error if threads are not started or if there is not enough memory. Then the closure is dropped, everything that was allocated for the thread is given back, and the kernel goes on.

### Which closures a thread can run

The closure and its values move to another thread, and the code that calls `spawn` may end before the new thread does. So the compiler refuses a closure that:

- has a value that must stay in its thread. In Rust, such a type is not `Send`. Examples are an `Rc` and the guard of a lock;
- borrows a local variable. In Rust, the closure is not `'static` then. `move` gives it the values themselves.

The same rules hold for the value that the closure returns, because it goes to the thread that calls `join`.

### When a thread may yield or wait

`yield_now`, `wait_until`, `sleep` and `join` panic if a spin lock is held, if interrupts are off, and inside a handler, because then `cpu::may_wait` is false (see [Locks and interrupts](locks.md#locks-and-interrupts)). Another thread could otherwise wait for a lock forever, because the thread that holds it is paused. The check does not depend on whether another thread is ready. So a mistake shows up in the first test, and not only when many threads run. In the same way, `wait_until`, `sleep` and `join` panic even if there is nothing left to wait for.

## The order of the threads

A thread is in one of these states:

| State | Meaning | What comes next |
|---|---|---|
| Ready | It waits for its turn. | The scheduler picks it: running |
| Running | The CPU core runs it. There is exactly one such thread. | It yields, or its turn is over: ready. It waits for an event or sleeps: blocked. Its closure returns: finished |
| Blocked | It waits for an event, or it sleeps. | It is woken: ready |
| Finished | It has ended, but its memory is not free yet. | The idle thread or the next `spawn` frees it. |

All ready threads are in one line. A thread that becomes ready goes to the end, and the scheduler always takes the first one. This is called *round robin*. With `n` threads that are ready or running, a thread waits for at most `n - 1` turns of others, so none is forgotten. There are no priorities.

The threads are in one table, and each has a slot there. The line of ready threads, those of sleeping and of finished ones, and the queues of waiting threads need no memory of their own, because each slot has the number of the next one. So a thread can move from one line to another without the heap, and an interrupt handler can wake it. Only `init` and `spawn` allocate. A slot is used again after its thread has been freed.

The table is in `table.rs`, which forbids `unsafe` code. A mistake there can give a wrong order or a panic, but no access to wrong memory. `scheduler.rs` connects the table with the memory of the threads, which needs `unsafe` code.

One lock protects the table. It is released before each switch, but interrupts stay off until the switch is done. So nothing can happen in between on one CPU core. With several cores, this will not be enough: another core could continue a thread before the first one has left its stack.

## When a turn is over

The timer pauses a thread that does not give up the CPU core. This is called *preemption*. It works like this:

1. Each thread starts with a full turn of 2 ticks when it continues. It does not matter how much of its last turn it used.
2. The handler of each [timer interrupt](interrupts.md#the-path-of-a-timer-interrupt) takes one tick off. The scheduler only learns the number of ticks so far, not where they come from.
3. At the end of a device interrupt, the kernel checks whether the running thread has ticks left. If it has none and another thread is ready, the kernel switches. This can be the interrupt of any device, not only of the timer.
4. The interrupted thread goes to the end of the line, as if it had yielded.
5. When it is its turn again, the interrupt returns, and the thread continues at the next instruction.

At step 3, all general-purpose registers of the interrupted code are already in the [frame](cpu.md#entry-stubs) that the interrupt has put on the stack of that thread. They stay there until step 5. So the [context switch](#the-context-switch) is the same as for a thread that yields, and the code does not notice that it was paused. A thread has at most one such frame from a device interrupt, because interrupts stay off from the interrupt to step 5.

This is the same if the interrupt has stopped a program in [user mode](user-mode.md#interrupts-while-a-program-runs). The switch then also changes the page tables and the stack for the next interrupt.

A turn can start right before a tick, so 2 ticks are between about 10 and 20 ms. If no other thread is ready at the end of the turn, the thread runs on. Once another one is ready, the next device interrupt switches.

### What is never paused

- **Code with interrupts off**, so code that holds a lock and code in `cpu::without_interrupts`. The interrupt waits until interrupts are on again. A thread can therefore run longer than its turn, for example while it writes a long log line. Ticks can also [get lost](interrupts.md#lost-ticks) then, which makes the turn even longer.
- **Exception handlers.** The code that they interrupt continues first. A breakpoint can stop code that holds a lock, so an exception never switches threads, also when the turn is over.
- **Interrupt handlers.** The switch comes after the handler has ended.

On a machine whose timer [gives no interrupts](interrupts.md#a-timer-that-gives-no-interrupts), threads only take turns when they give up the CPU core by themselves, and a [sleep](#sleeping) never ends.

### Data that threads share

Another thread can run between any two instructions where interrupts are on. So a value that several threads change must be behind a [lock](locks.md) or atomic. The compiler checks this with `Send` and `Sync`. It does not check steps that belong together: if a thread reads an atomic value and then writes a new one, another thread can change the value in between.

### Threads and the log

After each log line, the thread lets the next one run, if it [may wait](#when-a-thread-may-yield-or-wait). In QEMU without hardware acceleration, very few ticks arrive while code writes log lines without a pause, so the timer alone would not be enough there. A thread that logs next to a thread that only calculates writes one line for each turn of that thread.

A line goes to the serial port first and then to the screen. Each output has a lock of its own, so lines never mix. But the timer can pause a thread between the two outputs. So two lines of different threads can have a different order on the serial port and on the screen.

## Waiting for an event

Most threads wait most of the time, for example for a key press. A thread that waits should use no CPU time. For this, the event gets a `WaitQueue`:

```rust,ignore
static LETTER: SpinLock<Option<char>> = SpinLock::new(None);
static ARRIVED: WaitQueue = WaitQueue::new();

// The thread that waits:
let letter = ARRIVED.wait_until(|| LETTER.lock().take());

// Another thread, or an interrupt handler:
*LETTER.lock() = Some('a');
ARRIVED.wake_one();
```

The queue does not know whether the event has happened. It only knows which threads wait. So `wait_until` gets a check, and works like this:

1. Turn interrupts off and run the check. If it returns a value, the wait is over.
2. Put the thread at the end of the queue, and switch to the next thread. Interrupts are off from the check to the end of the switch.
3. After the thread is woken and has its turn, go back to step 1. Another thread may have been faster and taken the letter, so the check has to run again.

Without interrupts, nothing else can run between the check and the switch on one CPU core. So an event can never arrive unnoticed in between, which would leave the thread waiting forever. The code that causes the event has to change the data first and wake the queue after that.

`wake_one` wakes the thread that waits longest, and `wake_all` wakes all of them. A woken thread goes to the end of the line of ready threads. Both functions work in the handlers of device interrupts, and they do nothing if no thread waits. They take the lock of the scheduler, so the [breakpoint function](cpu.md#breakpoints) must not call them.

The check runs with interrupts off, so it should be short. It may take locks, but it must release them before it returns without a value. It must not wait itself. Both mistakes cause a panic.

`wait_until` also panics if threads are not started, because then no other thread could run meanwhile.

### Sleeping

`thread::sleep` lets other threads run until some time has passed. The time is counted in ticks of the [timer](interrupts.md#the-timer), about 10 ms each:

1. The duration is divided by the real length of a tick and rounded up.
2. One more tick is added. A sleep can start right before a tick, and this tick then says nothing about the time that has passed.
3. The thread goes into the line of sleeping threads. It is in the order of the ticks at which the threads are woken. Threads with the same tick stay in the order in which they came.
4. At each tick, the handler of the timer looks at the first thread in this line. If its tick has come, the thread goes to the end of the line of ready threads, and the handler looks at the next one.

So the work at a tick does not grow with the number of threads that sleep on. The search for the right place in the line is done by the thread that goes to sleep, with interrupts off.

A sleep takes at least the given time, and up to two ticks longer. After that, the thread waits for its turn like every other one. [Lost ticks](interrupts.md#lost-ticks) make a sleep longer, never shorter. A sleep of zero does not wait for a tick: it does the same as `yield_now`. A very long one, of more ticks than a 64-bit number can count, never ends.

`sleep` panics in the same cases as `wait_until`, also for a duration of zero.

### Waiting for the end of a thread

`spawn` returns a `JoinHandle`. Its function `join` waits until the thread has ended, and returns the value of the closure. If the thread has ended already, `join` returns at once.

- **Only one thread can wait** for the end of another one, because `join` uses up the handle and a handle cannot be copied. So no queue is needed: the slot of a thread has the number of the slot that waits for it.
- **A slot can be in use again** when `join` is called. The handle also has the number of the thread, which is never used again. If the number in the slot is a different one, the thread has ended.
- **The result** is in a small block of memory that the thread and the handle share. The one that gives up its share last frees the block. So the memory of the thread itself can be freed before anybody asks for the result.
- **If the handle is dropped,** the thread runs on. Its result is dropped at its end by the thread itself, or together with the handle if the thread has ended before. The idle thread never drops a result.

A thread that waits for its own end causes a panic. Two threads that wait for the end of each other are not noticed, and both wait forever.

### The idle thread

If every other thread waits, the *idle thread* runs. It is the only thread that is never in the line of ready threads, so it never takes a turn from another one. It does two things, again and again:

1. It frees the memory of threads that have ended, one at a time.
2. It turns interrupts off, checks that there is nothing more to free, and lets the CPU core sleep until the next interrupt. The CPU takes no interrupt between the instruction that turns interrupts on and the one that sleeps, so the core never sleeps through one.

If an interrupt handler, also that of the timer, wakes a thread while the idle thread runs, that thread runs at the end of the interrupt, without waiting for a tick.

The idle thread must never wait, because there would be no thread left to run. So it runs no code of others: a thread that has ended has already dropped its closure and all of its values.

### Functions that let the whole CPU core sleep

`cpu::wait_for`, `cpu::wait_for_interrupt` and `cpu::idle_forever` let the CPU core sleep and not only the thread. The other threads run once the turn of the sleeping thread is over, but it uses up each of its turns asleep. They are for code that runs before threads are started. Once threads run, only test kernels still use them.

## The end of a thread

A thread ends when its closure returns. Nothing can end it from outside, because its locks would stay locked and its values would not be cleaned up.

A thread cannot free the stack that it stands on. So its end has two parts:

1. The closure returns, and its values are dropped. The thread leaves its result for the [handle](#waiting-for-the-end-of-a-thread). It turns interrupts off, wakes the thread that waits for its end, goes into the line of finished threads, and switches to the next thread. It is never picked again.
2. The [idle thread](#the-idle-thread) frees the memory, as soon as no other thread is ready. If a new thread is started before that, `spawn` frees the memory of all finished threads first. In both cases, the CPU core runs another thread by then, so it has left the old stack.

If other threads are always ready and none is started, the memory of the finished threads stays in use. This is never more than what they used while they were running.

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
  in thread 3 "deep"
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
| The SSE, AVX and x87 registers | No | The kernel is built without them. In user mode, they are [turned off](user-mode.md#no-floating-point-numbers-yet). |
| CS, SS, DS, ES, FS, GS, CR3 and the stack pointer in the TSS | In Rust, only in the middle of a [program](user-mode.md#interrupts-while-a-program-runs) | They are the same for all kernel code. If the timer pauses a thread in the middle of a program, those of the program wait on the stack of the thread. |
| The shadow stack pointer | No | The CPU feature behind it is off. |

### A new stack

New code was never paused, so there is nothing to continue. Its stack gets the same contents as if it had been paused: zeros for five of the registers, the address of the function to run in the place of RBX, and the address of a short *start routine* as the return address.

The `ret` of the first switch leads to the start routine. It is written in assembly, because of one rule of the calling convention: before a `call`, the stack pointer must be a multiple of 16. After the `ret`, the stack pointer is the end of the stack, which is a multiple of 4096. So the start routine can use `call`. If the `ret` led to a Rust function directly, the stack would be off by 8 bytes in all of its code.

### Interrupts during a switch

Interrupts are off during a switch. The code that switches holds one interrupt guard, as described in [Locks and interrupts](locks.md#locks-and-interrupts). The switch panics if there is a second guard, because then the code holds a lock, and nobody could release it while the code is paused. It also panics inside an interrupt or exception handler. A handler would stay counted as running while other code runs. Some handlers also run on an [IST stack](cpu.md#the-task-state-segment-and-the-ist-stacks), which the next exception would overwrite.

- **The number of guards** is 1 before the switch and stays 1. The paused code has its guard on its own stack, and so has the code that continues.
- **Whether interrupts were on before the guard** belongs to the code. The switch keeps it in a local variable, on the stack of the paused code, and puts it back when that code continues. If the timer paused the code, interrupts were already off before the guard, and they come on again when the interrupt returns. Without this, code that had interrupts on could continue after code that had them off, and they would then stay off for good.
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
| `preemption` | Three threads and the main thread loop without giving up the CPU core. Each gets at least 10 turns. Ticks arrive in a thread that the timer started, so the PIC got its end-of-interrupt before the switch. After each step of the loop, interrupts are on and no handler counts as running. |
| `preemption_registers` | Three threads fill all general-purpose registers except RSP with known values and wait in a loop. Every register still has its value after the main thread had 20 turns. |
| `preemption_breakpoint` | The turn of the main thread is over, another thread is ready, and interrupts are off. A breakpoint must not switch, once with a lock held and once without. The first device interrupt afterwards must switch. |
| `thread_log` | Three threads write log lines without a pause. Without the timer, each line lets the next thread run, so the order is fixed. With the timer, no line starts in the middle of another one, and all threads make progress. |
| `wait_queue` | One thread sends 10,000 numbers to another one through a buffer for four, with two queues. Every number arrives once and in order. A tick that is due right after a check has failed still wakes the thread. The timer interrupt wakes the main thread 20 times while the idle thread runs. Three threads wait for one event: if they are woken too early, they wait again, and later one call wakes all of them. The idle thread frees the memory of a thread that has ended. |
| `join` | A result arrives if the thread ends before the wait begins, also when its memory is free already, and if it ends later. Every result is dropped once: by the thread if the handle is gone at its end, and otherwise with the handle. More than 400 threads run in groups, where each one waits for the one before. All sums are right, and all memory is free again after each group. |
| `join_itself` | A thread that waits for its own end causes a panic report with its name. |
| `sleep` | Before the timer runs, a sleep of zero lets another thread run and returns. Six threads sleep for 100 to 500 ms, started in a mixed order. The uptime grows by at least the time of each one, they wake in the order of their times, and the idle thread runs while all of them sleep. On a busy computer, some threads may start too late to say which order is right. Then the test starts them again. A sleeping thread also wakes if another one never gives up the CPU core. |
| `yield_with_lock`, `wait_with_lock`, `sleep_with_lock`, `thread_end_with_lock` | A thread that yields, waits or sleeps with a lock held, or ends with one, causes a panic report with its name. |
| `thread_stack_overflow` | A function that calls itself without end in a thread gives a double fault report. It says that the stack of a thread overflowed, and has the name of that thread. |
| `context_switch` | 10,000 switches to a second stack and back. Before each one, the six registers get new values, and after it every one must have its value, on both stacks. RSP + 8 is a multiple of 16 at the first instruction of the function given to the new stack. Then code on both stacks takes turns, with interrupts on in one and off in the other, and each has its own state after every switch. On the new stack, a lock can be taken and released, timer ticks arrive, and a breakpoint returns. The stack has a guard page on each side, its memory is free again at the end, and a stack without memory is an error. At the end, a breakpoint function tries to switch, which must panic. |

`context_switch` has no scheduler. Like `preemption_registers`, it uses `ferux_core::thread::switch_test`, which the Cargo feature `thread-tests` turns on.

Unit tests check the table of threads: the order, that a thread waits for one turn of each thread ahead of it, and that slots are used again but numbers are not. They also check that a turn ends after two ticks, that a thread alone runs on, that each thread starts with a full turn, and that threads which are always ready get equally many turns, with a difference of at most one. For waiting, they check that a blocked thread gets no turn, that the one that waits longest is woken first, and that the idle thread runs only if no other thread is ready, gives way at once, and can neither wait, sleep nor end. For sleeping, they check that threads wake in the order of their times and not too early, also if several have the same time, and that a thread whose time is never reached sleeps on. For `join`, they check that the end of a thread wakes the one that waits for it, and that a thread that has ended is not mixed up with the next one in its slot. Others check that a result is taken or dropped once, also when two threads give up their shares at the same time. One test makes about 20,000 steps in an order that looks random but is the same in every run, and compares the table with plain lists after each one. Other unit tests check that a closure is run or dropped exactly once, how names are cut, the first contents of a stack, that paused code continues only once, and the saved interrupt state. All of them also run [under Miri](testing.md#unit-tests-under-miri), one with fewer steps. Two more unit tests run on the host: one does the switch itself and compares the registers, and one tries the loop of `preemption_registers`. Miri cannot run them, because they need assembly.

The examples in the code documentation of `spawn` check that a closure with an `Rc`, with the guard of a lock or with a borrowed variable does not compile.
