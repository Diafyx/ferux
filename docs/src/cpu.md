# CPU setup

This chapter describes the tables that Ferux sets up in the CPU at boot. Limine starts Ferux in 64-bit mode with its own Global Descriptor Table (GDT), in bootloader-reclaimable memory that a later version of Ferux reuses. So Ferux builds its own tables in the kernel image and loads them early in boot. The code is in `ferux-core/src/cpu/gdt.rs`.

## The Global Descriptor Table

The GDT is a table of *segment descriptors*. In 64-bit mode, the CPU ignores most of what segments used to do, such as the base address and the size of code and data. The GDT is still needed for three things:

- The code segment tells the CPU to run 64-bit code, and in which ring. Ring 0 is the most privileged level, the one the kernel runs in.
- The stack segment register must hold a valid data segment.
- The GDT holds the descriptor of the Task State Segment, described below.

A *selector* picks an entry: it is the entry's offset in the table. Ferux's GDT has these entries:

| Selector | Entry |
|---|---|
| `0x00` | The null descriptor. The CPU requires the first entry to be empty. |
| `0x08` | Kernel code: 64-bit code, ring 0. |
| `0x10` | Kernel data: writable data, ring 0. |
| `0x18` | The TSS descriptor. A 64-bit TSS descriptor takes two entries. |

The code and data descriptors have their *accessed* bit set already, so the CPU never has to write it. The table is still in writable memory, because loading the task register marks the TSS descriptor as busy.

## The Task State Segment and the IST stacks

In 64-bit mode, the Task State Segment (TSS) holds no task state, only stack addresses. The important part for now is the *Interrupt Stack Table* (IST): up to seven stacks that the CPU can switch to before it runs the handler of an exception, whatever the stack pointer was before.

Some exceptions need this. A double fault often happens because the stack itself is broken, for example after a stack overflow. A handler that runs on the broken stack would fault again, and the CPU would reset. With its own stack, the handler can still print a report.

Ferux has three IST stacks of 16 KiB each, static in the kernel image:

| IST entry | Used for |
|---|---|
| 1 | Double fault |
| 2 | Non-maskable interrupt |
| 3 | Machine check |

The entries of the Interrupt Descriptor Table that use these stacks come with the exception handlers. The IST stacks have no guard pages.

The TSS has no I/O permission bitmap. The stack pointers for a change from user mode to the kernel are unused until Ferux has user mode.

## Loading the tables

`ferux_core::cpu::gdt::init` builds and loads the tables:

1. It writes the TSS, with the tops of the IST stacks, and the GDT, with the TSS address in its descriptor.
2. `lgdt` loads the GDT.
3. A far return reloads the code segment register (CS) with the kernel code selector. CS cannot be written with a plain `mov`.
4. The stack segment register (SS) and DS, ES, FS and GS are loaded with the kernel data selector. In 64-bit mode their base is 0, so memory accesses do not change. Ferux does not use the FS and GS base registers.
5. `ltr` loads the task register with the TSS selector.

The kernel calls `gdt::init` once, right after the log is set up, and logs `GDT and TSS loaded`. A second call changes nothing and returns an error, because the TSS descriptor is busy after the first `ltr`, and loading it again would fault.

`gdt::active` returns the tables and selectors that the CPU uses at the moment, as the CPU reports them.

## Testing

The `gdt` test kernel calls `gdt::init`, then checks that:

- the GDT and the TSS are in the kernel image, and the bootloader's GDT was not;
- CS, SS and the task register hold Ferux's selectors;
- a second call to `gdt::init` is refused.

Unit tests check the encoding of the descriptors.
