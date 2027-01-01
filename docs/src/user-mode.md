# User mode

This chapter describes how Ferux runs the code of a program with few rights, and how the CPU comes back to the kernel. The code is in `ferux-core/src/cpu/user_mode.rs`.

The Ferux kernel does not start programs yet, because it cannot load program files. Only the test kernels use this part, with a few instructions of machine code.

## Rings

The CPU runs code in one of four *rings*. The kernel runs in ring 0 and may do everything. Programs run in ring 3, which is called *user mode*. There, the CPU checks each instruction:

- Memory can be used only through pages that are [open to user mode](memory.md#memory-of-programs), and only in the way that the page allows.
- Instructions that control the machine, such as `hlt`, `cli` and writes to CR3, cause an exception.
- The instructions for I/O ports cause one too.

So a mistake in a program, or a program that attacks the kernel, cannot change memory of the kernel. It causes an exception, and the kernel decides what happens next.

## Running a program

For the kernel, running a program is a function call:

```rust,ignore
let mut context = UserContext::new(start_address, end_of_stack);
let exit = user_mode::run(&mut context, &mut space);
```

`UserContext` has the registers of a program while it does not run: the 15 general-purpose registers, the address of the next instruction, the stack pointer and the flags. `new` sets everything else to 0, so a new program gets no value from the kernel or from another program. `space` is the [address space](memory.md#memory-of-programs) of the program.

`run` returns when the program causes an exception or makes a [system call](system-calls.md). Then the context has the registers as they were at that moment. The kernel can change them and call `run` again, and the program goes on. To end a program, the kernel does not call `run` again and drops the address space.

`run` returns an `Exit`:

| Exit | Meaning |
|---|---|
| `Exception` | The program caused an exception. It has the vector, the error code if there is one, and for a page fault the address that the program tried to use. |
| `SystemCall` | The program made a [system call](system-calls.md). The registers in the context have its number and its arguments. |
| `InvalidContext` | The program did not run, because its [context is not allowed](#checks-before-the-change). |

A breakpoint (`int3`) is an exit like the others. The function for [breakpoints in the kernel](cpu.md#breakpoints) does not run for programs.

`run` borrows the address space exclusively. So the compiler makes sure that no other code changes the memory of the program, copies from it, or drops it while the program runs.

`run` panics if the code [may not wait](locks.md#locks-and-interrupts): with a spin lock held, with interrupts off, or in a handler.

## The way into user mode and back

1. `run` checks the context, turns interrupts off, and loads the page tables of the program into CR3.
2. An assembly routine pushes the six registers that a function must keep for its caller, as in the [context switch](threads.md#the-context-switch). Then it writes the stack pointer to the [Task State Segment](cpu.md#the-task-state-segment-and-the-ist-stacks).
3. It loads the segment registers for programs, all general-purpose registers of the program, and at last RIP, RSP, the flags, CS and SS with one instruction, `iretq`. The two low bits of the new CS are 3, so the CPU is in ring 3 from then on. The new flags also turn interrupts on.
4. The program runs until it causes an exception or makes a system call. [Interrupts](#interrupts-while-a-program-runs) stop it only for a while.
5. The CPU changes to ring 0, turns interrupts off, takes the stack pointer from the Task State Segment, and pushes its part of the frame there. So the kernel never uses the stack of the program, whose stack pointer can have any value. The [entry routine](cpu.md#entry-stubs) saves the registers.
6. `dispatch` sees that the frame is from user mode, and tells the entry routine not to go back to the program.
7. A second assembly routine copies the frame to `run`, loads the segment registers of the kernel, and takes the six registers off the stack. Its `ret` returns to `run`, as if step 2 had been an ordinary function call.
8. `run` reads the address of a page fault from CR2 and loads the page tables of the kernel. Only then do interrupts come back on, because another thread could cause a page fault too and change CR2.

No function in Rust is left in the middle, so every value is dropped as usual.

## Interrupts while a program runs

Interrupts are on in user mode, and a program cannot turn them off. The timer, the keyboard and other devices interrupt a program at any instruction. The CPU then takes the same way into the kernel as in step 5. `dispatch` calls the handler of the device, and goes back to the program. The program goes on as if nothing had happened: its general-purpose registers, its flags and its place in the code are in the frame on the kernel stack of its thread, and the handler does not change its segment registers.

A thread that runs a program has [turns](threads.md#when-a-turn-is-over) like any other thread. If its turn is over at the end of an interrupt, the scheduler switches to the next thread, and the program goes on when its thread has its next turn.

The [context switch](threads.md#the-context-switch) saves the state of kernel code. In the middle of a program, three more things on the CPU core belong to the program: the page tables in CR3, the stack pointer in the Task State Segment, and DS, ES, FS and GS. The switch takes care of them in these steps:

1. It finds another table in CR3 than the kernel's own, so the thread is in the middle of a program. It stores the three things on the stack of the thread.
2. It loads the kernel's own page tables and segments.
3. It changes the stack. The next thread runs.
4. Later, another switch changes back to the stack of this thread. It loads the three things again.
5. The interrupt returns to the program.

So the kernel code of every thread always finds the state of the kernel: a new thread, a thread without a program, and the idle thread need no special case. Nothing runs on the page tables of a paused program, except the program itself.

Interrupts are off in all of these steps, until the `iretq` that goes back to the program. So the CPU cannot use a wrong stack pointer from the Task State Segment, because it needs it only when it leaves user mode. A non-maskable interrupt can still arrive at any moment. It has a stack of its own, and the kernel is at the same addresses in both sets of page tables.

The thread is paused inside `run`, which has borrowed the address space. So the compiler makes sure that no other thread changes or frees the memory of a paused program.

## Checks before the change

A program can put any value into its registers. Most of them are harmless, because the kernel only stores them. Two are not, so `run` checks them each time:

| Register | Allowed | Reason |
|---|---|---|
| RIP | The [range for programs](memory.md#memory-of-programs) | If the address is not valid on the CPU, `iretq` causes an exception while it is still in ring 0. |
| RFLAGS | The flags that a program can also set itself, for example with `popfq` | The I/O privilege level and the flags for virtual 8086 mode would give the program rights. The interrupt flag is always on in a program, so it is not a part of the context, and a context that has it is refused. |

A program can cause the first error itself, with a jump to such an address. So a refused context is an ordinary result and not a panic.

The segments are not a part of the context. They always have the same values.

## What a program can use

| Part of the CPU | In user mode |
|---|---|
| General-purpose registers, RIP, RSP | Belong to the program. The kernel saves and restores them. |
| Flags | The program can change the ones for calculations and a few others. If it sets the trap flag, it ends with a debug exception after the next instruction. |
| DS, ES, FS, GS | Have the segment for user data at every start. A program can load other segments for programs, but they have no effect in 64-bit mode. |
| x87, MMX, SSE and AVX | [Off](#no-floating-point-numbers-yet) |
| I/O ports | Closed: the I/O privilege level is 0, and the Task State Segment has no permission bitmap. |
| `syscall`, `sysenter` | Off. They are other ways into the kernel, which Ferux does not use. |
| Local Descriptor Table | [Off](cpu.md#loading-the-tables). It could have more segments and other ways into the kernel. A selector for this table causes a general protection fault. |
| `int` | Only for the breakpoint, vector 3, and for [system calls](system-calls.md), vector 128 (`0x80`). All other gates are closed, see [the IDT](cpu.md#the-interrupt-descriptor-table). |

### No floating-point numbers yet

The kernel uses no x87, MMX or SSE registers and does not save them. If programs could use them, one program could read the numbers that another one has left there. So `idt::init` sets the EM bit in the control register CR0 at boot. From then on, an x87 instruction causes *device not available* (vector 7), and an instruction that uses MMX or SSE registers causes *invalid opcode* (vector 6). AVX needs a bit in CR4 that Limine clears before it starts the kernel, and Ferux does not set it.

`idt::init` also turns `syscall` and `sysenter` off. Limine starts the kernel with `syscall` turned off too, but the kernel does not depend on that.

## Exceptions that still stop the kernel

Three exceptions end in a [panic report](cpu.md#exception-reports), also if a program was running: a non-maskable interrupt, a double fault and a machine check. They mean a problem in the computer or the kernel:

- A non-maskable interrupt comes from the hardware, not from an instruction of the program.
- A double fault means that the CPU could not start the handler of another exception. The program can cause that first exception. But the CPU needs only tables and a stack of the kernel to start the handler, and the program can change none of them.
- A machine check means that the hardware has found an error, for example in the memory.

The report shows the registers of the program, with `CS=0x0000000000000023`.

An exception in the kernel itself is fatal as before.

## Limits

- **Nothing can end a program from outside.** A program with an endless loop does not stop other threads, but it uses its turns for good. `run` never returns then, so the thread and its memory stay in use.
- There is only one [system call](system-calls.md), with which a program ends itself. A program cannot read input or print text yet.
- On a CPU without UMIP, a program can find out some addresses and settings of the kernel, for example with `sidt` and `smsw`. It cannot use the memory there. Newer CPUs [forbid these instructions](cpu.md#protections-between-the-kernel-and-programs).
- A program can read the time stamp counter of the CPU.
- Each program has one thread.

## What Ferux does not protect against

The rules in this chapter stop a program from using memory of the kernel or of another program directly. But a program can also learn something from how long its own instructions take. Such attacks are called *side channels*. Ferux has no protection against them:

- **Meltdown.** Some CPUs, mainly older ones from Intel, let a program find out what is in the memory of the kernel. The kernel [logs a warning](memory.md#protection-against-meltdown) at boot if the CPU may have this error.
- **Spectre** and similar attacks. Almost every modern CPU runs instructions ahead of time, on a guess. A wrong guess has no result, but it can leave traces in the caches, which a program can measure.
- **Shared caches.** A program can find out which memory other code has used, by measuring how fast its own memory is.

So do not run a program that you do not trust together with secrets, such as passwords or keys.

## Testing

| Test kernel | Checks |
|---|---|
| `user_mode` | A new program sees 0 in all registers. All registers go in and come out, and the kernel gets its own ones back. A program goes on after a breakpoint. It sees only the segments for programs, cannot turn interrupts off, and ends with a debug exception if it sets the trap flag. Two programs have different data at the same address. The stack pointer can have any value. 31 forbidden actions each end the run with the right exception, for example `hlt`, a read of kernel memory, a write to code, a jump to data, an I/O port, x87 and SSE. A wrong RIP and wrong flags are refused. No frame is lost. Four threads run programs while the timer switches between the threads. |
| `user_mode_panic` | After a program has caused a page fault, a page fault in the kernel still gives a panic report with the segments and registers of the kernel. |
| `user_mode_double_fault` | The Task State Segment has no usable stack pointer when a program causes an exception. This gives a double fault report with the registers of the program. |
| `user_mode_with_lock` | Running a program while a lock is held gives a panic. |
| `user_mode_preemption` | Three programs run and never give up the CPU core. Two of them hold a value of their own in each register, and different data at the same addresses. They compare all of them in a long loop, report with a breakpoint, and start again. Each one must give three right reports after the timer has paused it in the loop. The third program never ends. It compares its segment registers, and checks that interrupts are on. Meanwhile, the main thread has at least 30 turns and always finds the state of the kernel, the timer counts, a loop in kernel code keeps its registers, and a key press wakes a thread. |
| `user_mode_threads` | Four threads cause page faults for 3 seconds, each at addresses of its own, while the timer switches between them. Every run ends with the right address and registers. Then 200 threads start in groups, run a program and end. No frame is lost. |

The case `user_mode_cpu_max` boots the first one again on a CPU with every feature that QEMU has, such as AVX. `user_mode` also runs the five instructions that [UMIP](cpu.md#protections-between-the-kernel-and-programs) forbids. They end the run on that CPU, and work on the default one.

Unit tests check which instruction pointers and which of the 64 flags are allowed, that a new context is empty, that the frame for `iretq` has the segments for programs, which vectors end the run of a program, that only vector 128 (`0x80`) is a system call, and the text for an exception.
