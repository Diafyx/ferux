# Locks

Several threads take turns on the CPU core, and an interrupt can stop any of them. If two pieces of code change the same data at the same time, the data can end up wrong. A *lock* prevents this: only the code that holds the lock can use the data. This chapter describes the locks of Ferux and says when to use which. The code is in `ferux-core/src/sync.rs` and `ferux-core/src/thread/mutex.rs`.

In Rust, the data is inside the lock. `lock()` returns a *guard*, and the data can be reached only through it. Dropping the guard releases the lock. So the compiler refuses code that uses the data without the lock.

## Which lock to use

| | `SpinLock` | `Mutex` |
|---|---|---|
| A thread that finds it locked | Waits in a loop | Sleeps, and other threads run |
| Interrupts while it is held | Off | On |
| Other threads while it is held | Do not run | Run |
| Waiting for an event or yielding while it is held | Not allowed, causes a panic | Allowed |
| In interrupt handlers | Allowed | Not allowed, causes a panic |
| Before threads are started | Allowed | Not allowed, causes a panic |
| Hold it for | A few steps | As long as the work takes |

- **`SpinLock`** is for short work, such as changing a few numbers or taking an item out of a list. It is the only choice for data that an interrupt handler uses. Timer ticks can [get lost](interrupts.md#lost-ticks) while it is held for long.
- **`Mutex`** is for work that takes long, such as talking to a slow device.
- **`WaitQueue`** is not a lock. It is for a thread that waits until something has happened, such as a key press. The data that says so is behind a `SpinLock` or atomic. See [Waiting for an event](threads.md#waiting-for-an-event).

Two more types are for special cases. `PanicLock` is a spin lock whose value a [panic report](panics.md#panics-while-a-lock-is-held) can use. `SetOnce` is for a value that is set once and never changes after that, so reading it needs no lock.

A thread can hold both kinds of locks at the same time, but only in one order: first the mutex, then the spin lock. Code that holds a spin lock must not lock a mutex, because it could have to wait.

## The mutex

```rust,ignore
use ferux_core::sync::Mutex;

static NAMES: Mutex<Vec<String>> = Mutex::new(Vec::new());

let mut names = NAMES.lock();
names.push(read_name_from_a_slow_device());
drop(names);
```

- `lock()` returns the guard. If another thread has the mutex, the caller sleeps until it gets it.
- `try_lock()` never sleeps. It returns nothing if the mutex is locked, also if the caller itself has it.
- Dropping the guard unlocks the mutex.

### Who gets it next

When a mutex is unlocked, the thread that waited longest gets it. The mutex is *handed over*: the thread that unlocks it makes the waiting one the owner, and wakes it. It is never free in between. So a thread that asks later cannot be faster, and no thread waits forever while others take the mutex again and again.

The price is time. The new owner first has to get its turn, behind all threads that are ready. If many threads want the same mutex all the time, almost every unlock costs a switch to another thread. So it is still better to hold a mutex only as long as necessary.

### How it works

A mutex has three parts: the number of the thread that has it, a queue of waiting threads, and the value.

1. `lock()` turns interrupts off and looks at the number. If there is none, it writes the number of its own thread there, and the thread has the mutex.
2. Otherwise the thread goes to the end of the queue and sleeps. Interrupts are off from the look to the sleep, so the mutex cannot be unlocked unnoticed in between.
3. Dropping the guard takes the first thread out of the queue, writes its number, and wakes it, all in one step with interrupts off. If the queue is empty, the mutex is free.
4. The woken thread finds its own number and goes on.

The number is behind a `SpinLock`, and only the thread with that number has a guard. The timer can pause a thread before or after each of these steps, but the number always says who has the mutex. So two threads never have it at the same time.

### Mistakes that cause a panic

These rules are checked on every call of `lock` and `try_lock`, also if the mutex is free. So a mistake shows up the first time that the code runs, and not only when two threads want the mutex at the same moment.

- **Threads are not started.** Nobody could run while the caller sleeps.
- **A spin lock is held, or interrupts are off.** Then `cpu::may_wait` is false, see [below](#locks-and-interrupts).
- **The code runs in a handler.** The interrupted thread would be the owner, and it knows nothing about it.

`lock` also panics if the thread has the mutex already. It would wait for itself forever.

**A log line must not lock a mutex.** The log holds a spin lock while it formats a line. So code that formats a value, such as an implementation of `Display`, panics if it locks a mutex. Read the value first and then log it:

```rust,ignore
let count = NAMES.lock().len();
info!("{count} names");
```

### What the mutex does not notice

- Two threads that each have one mutex and wait for that of the other one sleep forever. To prevent this, all code has to lock several mutexes in the same order.
- A guard that is passed to `mem::forget` never unlocks the mutex. It stays locked, also after the thread has ended. This is safe, but every thread that asks for it sleeps forever. The number of a thread is never used again, so no later thread is mistaken for the owner.

### The guard and other threads

The guard must be dropped by the thread that locked the mutex, so it is neither `Send` nor `Sync`. The compiler refuses to move it to another thread. The value can be reached from every thread that can reach the mutex, so a mutex can be shared only if its value is `Send`.

### During a panic report

A [panic report](panics.md) runs when no other thread runs any more, and it cannot wait. As with a spin lock, `lock` and `try_lock` halt the CPU core then. The panic message can own a guard and drop it while the report is printed. This does nothing: the mutex stays locked, and the report goes on.

## Locks and interrupts

In this section, *lock* and *guard* mean a spin lock and its guard. A mutex leaves interrupts on.

An interrupt can stop the code on a CPU core at any instruction and run a handler. If that code holds a spin lock and the handler tries to take the same lock, the handler waits forever: the code that would release the lock cannot run until the handler returns.

So every spin lock in Ferux follows one rule: **while it is held, interrupts are off on that CPU core.** `ferux_core::sync::SpinLock` does this by itself:

1. `lock()` turns interrupts off, then waits for the lock and takes it.
2. Dropping the guard releases the lock, then turns interrupts back on, but only if no other lock is held and they were on before the first lock was taken.

The guards are counted, so locks can be released in any order. Interrupts stay off until the last one is released. `ferux_core::cpu::without_interrupts(f)` runs `f` with interrupts off and counts as a guard in the same way. So does `cpu::wait_for(ready)` while it calls `ready`. If `ready` returns a lock guard, interrupts stay off until that lock is released.

`ferux_core::cpu::enable_interrupts` turns interrupts on. It is refused:

- if the IDT is not loaded yet, because the first interrupt would reset the CPU core;
- while a lock is held or `without_interrupts` is running, because that would break the rule above;
- inside an interrupt or exception handler, because each new interrupt could start another handler on top of it, until the stack overflows.

To know the last case, the code that every handler runs through counts the handlers that are running. The interrupt flag and the count of guards cannot tell a handler from normal code that holds a lock. `cpu::interrupts_enabled` reports the current state of the flag.

The same code checks that a handler releases every lock that it takes. A handler can keep one, for example if it passes the guard to `mem::forget`. The next code that needs this lock would wait forever, so the kernel panics as soon as the handler returns.

`ferux_core::cpu::may_wait` says whether the running code may wait for something that other code or an interrupt has to do. It may if interrupts are on and no guard exists. So the answer is no while a spin lock is held, inside `without_interrupts`, and inside a handler. A `Mutex` does not count. `cpu::wait_for`, `thread::yield_now`, `thread::sleep`, `WaitQueue::wait_until`, `JoinHandle::join`, `Mutex::lock`, `Mutex::try_lock` and [`user_mode::run`](user-mode.md#running-a-program) panic if the answer is no.

The guard of a spin lock must be dropped by the thread that took the lock, so it is neither `Send` nor `Sync`.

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

## Testing

| Test kernel | Checks |
|---|---|
| `mutex` | Four threads add 1 to a shared number 10,000 times each. Each one reads the number, lets the others run, and then writes the new one. No change is lost. While one thread holds a mutex and waits for 10 ticks, the ticks arrive, another thread works, and a third one waits for the mutex. Five threads ask for a mutex one after the other and get it in this order, before a thread that asks right after the unlock. A mutex can be unlocked with a spin lock held, and a forgotten guard keeps it locked. |
| `mutex_twice`, `mutex_with_lock`, `mutex_in_handler` | A thread that locks a mutex twice, or locks one while it holds a spin lock, causes a panic report with its name. So does a handler that calls `try_lock`, with the name of the interrupted thread. |
| `mutex_message_guard` | A panic message owns the guard of a mutex for which another thread waits. The message drops the guard, and the report is still complete. Afterwards, `lock` halts the CPU core. |
| `lock_interrupts`, `handler_lock` | The rules for spin locks and interrupts, see [Testing](testing.md#tests-in-qemu). |

Unit tests check who has the mutex. One of them makes about 20,000 steps in an order that looks random but is the same in every run. In it, six threads of the real table of threads lock and unlock a mutex, and after each step the owner must be the one that a plain list says. Another one lets four threads of the host change the value. All of them also run [under Miri](testing.md#unit-tests-under-miri), with fewer steps, which finds two threads that use the value at the same time.

The examples in the code documentation of `Mutex` and `MutexGuard` check that a guard cannot move to another thread, and that a value which must stay in its thread cannot be in a shared mutex.
