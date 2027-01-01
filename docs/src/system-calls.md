# System calls

This chapter describes how a program asks the kernel for something, and lists all calls. The numbers are in the crate `ferux-abi`. The code that handles the calls is in `kernel/src/system_calls.rs`.

A program in [user mode](user-mode.md) can only calculate and use its own memory. For everything else it needs the kernel. A *system call* is the way to ask: the program says what it wants in registers, and a special instruction changes to the kernel. Afterwards the program goes on with the next instruction, and finds the answer in two registers.

The Ferux kernel does not start programs yet. Only the test kernels make system calls, with a few instructions of machine code.

> [!WARNING]
> The calls, their numbers and their errors can change in every version of Ferux before 1.0. Programs have to be built again for each version.

## Making a call

The instruction is `int 0x80`.

| Register | Before the call | After the call |
|---|---|---|
| RAX | The number of the call | 0, or the code of the error |
| RDI, RSI, RDX, R10, R8, R9 | Arguments 1 to 6 | The same values, except for RDX |
| RDX | Argument 3 | The result, or 0 after an error |
| RCX, R11 | Not used | 0 |

All other registers, the flags and the stack keep their values. A call ignores the registers of arguments that it does not have.

The error and the result have a register each. So a result can use all 64 bits, and no result can look like an error.

The kernel sets RCX and R11 to 0, although it does not need them. The CPU has a faster instruction for system calls, `syscall`, which overwrites both. If Ferux uses it one day, this table does not have to change.

## Calls

| Number | Name | Arguments | Result |
|---|---|---|---|
| 1 | `exit` | The exit code | The call does not return. |
| 2 | `console_write` | The address and the length of a text | 0 |
| 3 | `time_now` | | The time in nanoseconds |
| 4 | `sleep_until` | A time in nanoseconds | 0 |

`exit` ends the program. Exit code 0 means that the program did its work. The program decides what other codes mean.

`console_write` writes a text to the log of the kernel. The text has at most 1024 bytes and should be UTF-8. Each line of it becomes a line of the log, with the thread of the program in front:

```text
[INFO ] Program in thread 3 "greeter": Hello
```

The kernel replaces bytes that are not valid UTF-8 and characters that control a terminal or the direction of text. So a program cannot clear the screen, and each line that it writes has its thread in front. Only on the screen of Ferux, a long line goes on in the next row, without a mark. After an error, nothing of the text was written. The [screen](console.md) has only the letters of ASCII and shows `?` for others.

`time_now` returns the time since the timer started. It changes only with each [tick](interrupts.md), about every 10 ms.

`sleep_until` lets other threads run until `time_now` is at least the given time. If that is so already, it returns at once. A program that works in steps of equal length adds the length to the last time, so its own run time does not add up. A very large time means that the program sleeps for good.

No call has the number 0, so a program that forgets to set RAX gets an error.

## Errors

| Code | Name | Meaning |
|---|---|---|
| 1 | `UnknownCall` | No call has this number. |
| 2 | `BadAddress` | The program has no memory at some of the addresses. |
| 3 | `TextTooLong` | The text has more than 1024 bytes. |

An error does not end the program. It goes on, and can do something else.

## How the kernel handles a call

1. `int 0x80` changes to ring 0 through vector 128 (`0x80`) of the [Interrupt Descriptor Table](cpu.md#the-interrupt-descriptor-table). This gate and the one for breakpoints are the only ones that a program can use with an `int` instruction.
2. The way back to the kernel is the same as for an exception of a program, see [User mode](user-mode.md#the-way-into-user-mode-and-back). `user_mode::run` returns `Exit::SystemCall`, and the registers of the program are an ordinary value.
3. The kernel calls `system_calls::handle` with these registers. It does the work and puts the answer into them. Its own result says whether the program goes on or has ended.
4. If the program goes on, the kernel calls `run` again.

So a call is handled by ordinary code in the thread of the program: on the stack of the thread, with the page tables of the kernel, and with interrupts on. It may wait, and other threads have their turns meanwhile. When a program ends, the function that runs it returns like any other function, and Rust frees everything that it owns.

`handle` is outside the [trusted core](architecture.md#the-trusted-core) and has no `unsafe` code. The trusted core does not know what the numbers mean. It only opens the gate and returns the registers.

Every value in the registers comes from the program and can be wrong, by mistake or on purpose. `handle` gives an error for a wrong value, and never causes a panic. It checks a length before it copies anything, and it copies the memory of a program [only once](memory.md#copying-data).

`handle` reaches the rest of the kernel through the trait `System`, which has four functions: read memory of the program, write a line, get the time, and sleep. The unit tests use a simple replacement for it, so they run on the host without a program.

## Limits

- A program cannot read input.
- There are no rights yet. Every program can make every call, and can fill the log.
- Interrupts are off while a line is written. A program that writes many long lines can cause [lost ticks](interrupts.md#lost-ticks), and then the clock goes too slowly.
- Nothing can end a program that sleeps.
- The way through `int 0x80` is slower than `syscall`.

## Testing

The `system_calls` test kernel checks that:

- the kernel sees every register of the program, and gets its own registers back;
- the kernel can wait in a call, and uses its own page tables and stack segment;
- after a call with an unknown number, the program sees the error, and only RAX, RDX, RCX and R11 have changed;
- the flags of the program stay the same, also with the direction flag, the alignment check flag or the trap flag set;
- a program ends with its exit code, which can be any number of 64 bits;
- `int` with each of the 254 vectors other than 3 and 128 gives a general protection fault;
- the calls of four threads do not mix while the timer switches between the threads, and while some calls sleep.

The `program_calls` test kernel makes the other calls. The test runner looks for the lines of the programs in the serial output. The kernel checks that:

- a wrong address and a wrong length give the right error, and nothing of the text is written;
- a program reads the same time as the kernel, and a sleep lasts until the given time;
- one program runs while another one sleeps.

Unit tests check the numbers in `ferux-abi`, and call `handle` with wrong numbers, wrong addresses, long and broken texts, and with 50,000 sets of registers that look random but are the same in every run.
