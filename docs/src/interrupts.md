# Interrupts and timer

This chapter describes how hardware interrupts reach Ferux, and the timer tick, the first hardware interrupt that Ferux handles. The code is in `ferux-core/src/pic.rs`, `ferux-core/src/apic.rs` and `ferux-core/src/timer.rs`, and the interrupt handlers are dispatched in `ferux-core/src/cpu/idt.rs` (see [CPU setup](cpu.md)). Every lock turns interrupts off while it is held, as described in [Locks and interrupts](locks.md#locks-and-interrupts). A program in user mode is interrupted in the same way as kernel code, see [User mode](user-mode.md#interrupts-while-a-program-runs).

## The path of a timer interrupt

1. The PIT, the legacy programmable interval timer, raises line 0 of the first PIC.
2. The PIC passes the interrupt on to its output, which is wired to the LINT0 pin of the CPU core's local APIC.
3. The local APIC hands the interrupt to the core, which asks the PIC for its vector: 32.
4. The core runs the entry stub for vector 32 from the IDT, and `dispatch` passes the interrupt to the timer.
5. The timer counts the tick, wakes the [threads whose sleep is over](threads.md#sleeping), takes the tick off the turn of the [running thread](threads.md#when-a-turn-is-over), and runs the tick function, if there is one.
6. `dispatch` sends the PIC an *end-of-interrupt*, so it can report the next interrupt.
7. The handler does not count as running any more.
8. If the turn of the running thread is over and another thread is ready, the kernel [switches](threads.md#the-context-switch) to that one. The interrupted thread stays paused here, inside its interrupt, until it is its turn again.
9. The interrupted code continues, with interrupts on.

The order of steps 6 to 8 matters. The thread may be paused for a long time. If the end-of-interrupt came after the switch, the PIC would hold back all further ticks until the thread continues. So the timer could not pause the next thread. If the handler still counted as running, the next thread could not wait or yield. An interrupt from the keyboard goes through the same steps, so it can switch threads too.

## The PICs

The two legacy 8259 programmable interrupt controllers (PICs) collect the interrupt lines of the older devices, 16 in all: lines 0 to 7 on the first PIC and lines 8 to 15 on the second, which reports to the first PIC through its line 2.

The firmware chooses the vectors of the PICs. A PC BIOS gives the first PIC vectors 8 to 15, which are CPU exceptions in 64-bit mode. So Ferux moves the lines to vectors 32 to 47, and masks every line except line 0, the timer. A driver unmasks its own line once its device is set up, as the [keyboard](keyboard.md) driver does with line 1. Line 2 stays masked while no line of the second PIC is in use.

A PIC can report a *spurious* interrupt on its lowest-priority line, 7 or 15, when a line goes away before the CPU core takes it. Its in-service register then shows no interrupt on that line. Ferux reads the register for every interrupt on line 7 or 15, and does not handle a spurious one. A spurious interrupt gets no end-of-interrupt, except that the first PIC still needs one for a spurious line 15, because it saw a real interrupt on its line 2.

## The local APIC

Each CPU core has a local APIC, which takes interrupts to that core. Limine turns it on and masks its local interrupt entries, so the PICs cannot reach the core at first. Ferux maps the local APIC registers with [`map_device_page`](memory.md#device-registers), and sets the entry for the LINT0 pin to *ExtINT* delivery, unmasked. The core then asks the PIC for the vector of each interrupt, as if there were no local APIC. These interrupts need an end-of-interrupt only at the PIC, not at the local APIC. The other entries stay masked, also the one for the LINT1 pin, which can carry [non-maskable interrupts](cpu.md#the-task-state-segment-and-the-ist-stacks).

The local APIC also has a *spurious* vector, for an interrupt that was masked just as the core took it. Limine sets it to 255, and Ferux checks this before it routes the PICs. The register that holds it must read exactly `0x1ff`, the value that the Limine boot protocol promises. A spurious interrupt on vector 255 needs no handling and no end-of-interrupt.

A local APIC can also be in *x2APIC mode*. Its registers are then reached with special CPU instructions instead of through memory, and Ferux does not support that yet. Limine tries to turn the mode off, but on some machines the firmware locks it. Ferux checks the mode before it maps the registers. If the local APIC is missing, turned off, in x2APIC mode or not set up as expected, `timer::init` returns an error with the reason, and the kernel stops the boot with a panic report, such as `could not start the timer: Route(X2ApicMode)`.

Ferux does not use the I/O APIC, which routes device interrupts in newer systems, or the local APIC timer yet. Limine masks the I/O APIC entries for device interrupts.

## The timer

The PIT counts down from a *divisor* at a fixed input clock of 3579545 / 3 Hz, about 1.193182 MHz, and raises line 0 once in each round, when it starts again from the divisor. Ferux uses channel 0 in mode 2, the rate generator, with the divisor 11932, the whole number nearest to 100 ticks per second. The real rate is about 99.998 Hz.

`ferux_core::timer` offers:

| Function | What it does |
|---|---|
| `timer::init(on_tick)` | Sets up the PICs, routes them through the local APIC and starts the PIT, with interrupts still off. `on_tick` is an optional function that runs on every tick. It is refused if called a second time, before `paging::init` has switched the page tables, or if the local APIC is missing or not set up as expected. |
| `timer::is_running()` | Whether the timer has been started. This does not mean that ticks arrive. |
| `timer::wait_for_tick()` | Waits for the next tick, with a time limit, and returns whether it came. |
| `timer::ticks()` | The number of ticks since the timer started. |
| `timer::uptime()` | The time since the timer started, from the ticks and the real tick length. The rounding of the tick rate adds no error, but [lost ticks](#lost-ticks) do. |
| `timer::frequency_millihertz()` | The real tick rate, in thousandths of a hertz: 99998. |

The tick function runs in the interrupt handler, with interrupts off. If it waits for a lock that the interrupted code holds, the CPU core hangs. A lock turns interrupts off while it is held, so a tick never arrives while the interrupted code holds one. The tick function may therefore write to the log. It cannot turn interrupts on: `cpu::enable_interrupts` is refused inside a handler. It must not allocate or free memory on the [kernel heap](heap.md#rules-for-code-that-allocates). An attempt panics.

The kernel calls `timer::init` once, after the IDT is loaded and Ferux's own [page tables](memory.md#page-tables) are active, and logs the rate. Then it turns interrupts on with `ferux_core::cpu::enable_interrupts`:

```text
[INFO ] Timer: PIT at 99.998 Hz (100 Hz requested)
[INFO ] Interrupts enabled
```

### A timer that gives no interrupts

On some machines the PIT accepts its setup, but its interrupts never arrive. Code that sleeps with `hlt` until the next tick would then sleep forever. So before anything relies on ticks, `timer::wait_for_tick` checks that one arrives. It does not sleep, and it takes its time limit from the time stamp counter, which every x86-64 CPU has and which needs no interrupts. Ferux does not know how fast this counter runs. The limit of 2,000,000,000 cycles is about 0.7 seconds at 3 GHz, and at least 0.2 seconds, or 20 ticks, at any speed up to 10 GHz. If the code that waits did not run for a while, because other threads had their turns or because the host paused a virtual machine, that gap counts as at most 1,000,000 cycles. So such a pause does not lead to a false warning. A working timer ends the wait after at most one tick, about 10 ms. If other [threads](threads.md#when-a-turn-is-over) are ready, their turns can come on top.

`keyboard::init` makes this check first, because the time limits of the keyboard setup are counted in ticks. If no tick arrives, the kernel logs a warning and finishes the boot without a keyboard:

```text
[WARN ] The timer gives no interrupts, so the keyboard is not started
```

In such a boot, `timer::ticks` and `timer::uptime` stay at 0, and [`thread::sleep`](threads.md#sleeping) never returns. Ferux has no other timer to fall back to yet.

### Lost ticks

A PIC remembers at most one waiting interrupt for each line. If interrupts stay off until a second tick is due, one of the two ticks is lost. `timer::ticks` and `timer::uptime` then stay behind for good, by about 10 ms for each lost tick.

This can happen while the kernel writes to the log, because a lock keeps interrupts off while it is held:

- The serial lock is held for a whole line. At 115200 baud, one character takes about 87 microseconds, so a line of more than about 115 characters takes longer than one tick, and a second tick can be due before it is finished. From about 230 characters on, at least one tick is always lost.
- The console lock is held while a line is drawn on the screen. When the screen is full, this includes [scrolling](console.md#the-console), which can be slow on real hardware.

A lost tick also makes the turn of the running thread longer, and every [sleep](threads.md#sleeping) that has not ended yet.

So the uptime is not an exact clock. How many ticks are lost on real hardware has not been measured yet.

## Waiting for interrupts

The CPU core sleeps with `hlt` while it has nothing to do, instead of spinning. `ferux_core::cpu` offers three functions for this:

| Function | What it does |
|---|---|
| `cpu::wait_for_interrupt()` | Sleeps until one interrupt has been handled. |
| `cpu::wait_for(ready)` | Sleeps until `ready` returns a value. It calls `ready` at the start and each time that the code continues after an interrupt, and never sleeps through the interrupt it waits for. |
| `cpu::idle_forever()` | Sleeps between interrupts, for good. |

They let the whole CPU core sleep, so they are for code that runs before [threads](threads.md) are started. A thread [waits in a queue](threads.md#waiting-for-an-event) or [sleeps](threads.md#sleeping) instead, so that others can run meanwhile. If all of them wait, the [idle thread](threads.md#the-idle-thread) lets the CPU core sleep.

## Unexpected interrupts

A PIC line without a driver is masked, so an interrupt on it should never arrive. If one does, `dispatch` treats it as fatal, like any other unexpected vector, and the report starts with `unexpected interrupt (vector N)`.

## Testing

| Test kernel | Checks |
|---|---|
| `timer_ticks` | The timer starts, a second `timer::init` is refused, the PICs report only the timer line as unmasked (read with `pic::masked_lines`), and 50 ticks arrive while the kernel sleeps with `hlt`. Their uptime is between 500 and 600 ms. The test does not compare with the host clock, because emulated time on a busy machine is not exact. So it does not notice lost ticks. If the ticks never arrive, the runner stops the test after its time limit. |
| `timer_log` | The tick function writes 20 log lines while the main code writes log lines in a loop. Both take the serial and console locks. Without locks that turn interrupts off, the tick function would wait forever for a lock that the main code holds. |

The main code in `timer_log` pauses for a few milliseconds after each line, busy-waiting without I/O. In QEMU without hardware acceleration, only a few ticks arrive in each second while code writes log lines without a pause. If a tick is due while interrupts are off, QEMU often does not deliver it in the short moments when they are on.

The `timer_missing` test case boots the Ferux kernel in a machine without a PIT (`-machine pit=off`). The kernel must log the warning and finish the boot. The case checks the warning. It cannot show an endless wait, because in QEMU the keyboard setup finishes even without ticks.

The `boot` test checks the timer and interrupt lines in the boot log. The runner waits half a second after the last line before it stops QEMU, so about 50 ticks arrive while it checks that no panic report appears.

Unit tests check the PIT divisor, the uptime arithmetic, how many ticks a [sleep](threads.md#sleeping) takes, the time limit of the wait for a tick, the PIC masks and vectors, which values of the local APIC registers are accepted, and which PICs get an end-of-interrupt.
