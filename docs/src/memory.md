# Memory

This chapter describes how Ferux hands out physical memory, the page tables that decide which virtual addresses lead to it, how the kernel gets memory of its own, and which memory programs have.

## The frame allocator

Physical memory is managed in *frames* of 4 KiB, the page size of the CPU. The frame allocator keeps track of which frames are free, and hands them out. The code is in `ferux-core/src/frames/`.

The kernel calls `ferux_core::frames::init()` once at boot, which reads the [copy of the memory map](boot.md#copies-of-the-responses). Nothing that needs memory can start without it, so if it fails, the boot stops with a [panic report](panics.md) that says why, such as `NoUsableMemory`.

These frames can be handed out:

- Only frames in *usable* regions of the memory map and, later in the boot, in [regions that the bootloader used](#reusing-the-bootloaders-memory). A frame that is only partly in such a region is left out.
- Only frames at or above 1 MiB. Other CPU cores start in 16-bit mode and need memory below that, so Ferux keeps it for them.

Limine guarantees that a usable region overlaps no other region. Ferux checks this anyway and refuses the memory map otherwise, because a mistake there would hand out memory that is in use.

### Allocating and freeing

| Function | Result |
|---|---|
| `frames::allocate()` | One frame |
| `frames::allocate_contiguous(count, align)` | `count` frames in a row. The number of the first frame is a multiple of `align`, so 512 gives an address that is a multiple of 2 MiB. |
| `frames::counts()` | How many frames are free and used |

Both allocation functions return a `Frames` value, or the error `OutOfFrames` if there are not enough free frames. Running out of memory is not a panic: the caller decides what to do. A `count` or an `align` of 0 is a mistake in the caller, so it panics.

A `Frames` value is the only way to reach its memory. `bytes()` and `bytes_mut()` give access to it, and `physical_address()` returns where it is. It has these rules:

- **It has one owner.** Dropping the value gives the frames back. So safe code cannot use frames after it gave them back, and cannot give them back twice. Both mistakes fail to compile.
- **It starts as zeros.** The allocator fills the frames every time it hands them out, so a new owner never sees old data. It does this after it released its lock, so interrupts are not off during the writes.
- **It can be kept for good.** `core::mem::forget` gives up the value without freeing the frames. The [kernel heap](heap.md) keeps its frames in a similar way: inside `ferux-core`, it can turn the value into a pointer.

### The bitmap

The allocator has one bit for each frame, from physical address 0 to the end of the last frame that is usable or that the bootloader used. A set bit means free. Memory that cannot be handed out has clear bits, the same as frames in use.

The bitmap needs 32 KiB for each GiB of physical addresses. Its size depends on the machine, so it cannot be part of the kernel image. `init` puts it at the start of the first usable region that is large enough, and never hands out its frames.

A search takes the first free frames that fit. It looks at 64 frames at a time, and starts at the first word of the bitmap that may have a free frame.

Only the code that touches memory needs `unsafe`: placing the bitmap, filling frames with zeros, and giving access to their contents. The bookkeeping in `ferux-core/src/bitmap.rs` has none.

### Reusing the bootloader's memory

Limine and the firmware used some memory before Ferux started: for the responses, the first stack, a GDT, page tables, and code and data of the firmware's boot phase. The memory map calls it *bootloader reclaimable*. In QEMU, it is tens of MiB.

`frames::reclaim_bootloader_memory()` adds this memory to the free frames and returns how many frames that is. The kernel calls it once, right after the switch to its own page tables. The rules are the same as for usable memory: only whole frames, none below 1 MiB, and none of it is used if one of the regions overlaps another region.

Data that is still needed would be overwritten. This is why nothing needs it:

| What Limine left there | What Ferux uses instead | What makes sure of it |
|---|---|---|
| The responses | [Copies](boot.md#copies-of-the-responses) in the kernel image | The function takes the only value of the type `BootloaderMemory`. Every reference to a response borrows that value, so the compiler refuses any use after this point. |
| The first stack | The [kernel stack](cpu.md#the-kernel-stack) | The entry point switches for good. `paging::init` checks the stack pointer. |
| The GDT | Ferux's own [GDT](cpu.md#the-global-descriptor-table) | The function asks the CPU for the address of the active GDT. It is refused if that is outside the kernel image. |
| The page tables | Ferux's own page tables | The function is refused before the switch. |

Limine starts no other CPU cores, because Ferux does not ask for them. If it did, those cores would wait on stacks in this memory.

Limine also turns off the IOMMUs, which translate the addresses that devices use. Their tables may be in this memory too. Limine keeps them on only if a kernel asks for that, and Ferux does not.

The firmware must stop using this memory when its boot services end. Ferux cannot check that.

A request from another crate could change this: it could make Limine start the other CPU cores, or give that crate a pointer into this memory. [Limine requests](boot.md#limine-requests) describes how Ferux makes sure that Limine ignores such requests.

ACPI tables have a kind of their own in the memory map. Ferux does not reuse them.

### Not supported yet

- All CPU cores will share one lock and one bitmap. Ferux runs on one core for now.

## Page tables

Limine starts Ferux on page tables that Limine built. During the boot, Ferux builds its own page tables and switches to them. The code is in `ferux-core/src/paging/`.

The CPU translates every virtual address to a physical address through *page tables*. Ferux uses 4-level paging. Each table is 4 KiB and holds 512 entries:

| Level | Table | One entry covers |
|---|---|---|
| 4 | The top-level table. CR3 holds its physical address. | 512 GiB |
| 3 | | 1 GiB |
| 2 | | 2 MiB |
| 1 | The page table | One 4 KiB page |

An entry at level 3 or 2 either points to the next table or maps a *large page* of 1 GiB or 2 MiB itself. An entry has a *present* bit: if it is clear, the CPU raises a page fault on any access through it. Other bits control writing, running code and caching.

Ferux asks Limine for 4-level paging with the paging mode request, even on a CPU that supports 5-level paging. The code still checks CR4 and refuses to change any page table if 5-level paging is on.

### The address space

Ferux's own page tables map these ranges. No other address is mapped.

| Virtual addresses | What is there | Access |
|---|---|---|
| Below `0x0000800000000000` | Nothing. This half is for [programs](#memory-of-programs). | None |
| From the HHDM offset, `0xffff800000000000` in QEMU | The *higher-half direct map* (HHDM): physical address `p` is at virtual address `HHDM offset + p` | See the next table |
| 1 GiB from `0xffffff0000000000` | [Kernel memory](#kernel-memory) and [device registers](#device-registers). Empty at the switch. | Read, write |
| From `0xffffffff80000000` or above | The kernel image: headers and constants | Read |
| | The kernel image: code | Read, execute |
| | The kernel image: constants that hold addresses | Read |
| | The kernel image: variables and the kernel stack | Read, write |

Limine chooses the HHDM offset, and Ferux keeps it. So a pointer into the direct map stays valid when the page tables change. The direct map is how Ferux reaches frames from the allocator and the page tables themselves. It has only the memory that Ferux uses:

| Physical memory | In the direct map |
|---|---|
| Usable memory | Read, write |
| Bootloader-reclaimable memory | Read, write. The frame allocator hands it out later in the boot. |
| The framebuffer | Read, write, and *write-combining*: the CPU collects writes and sends them together, which makes drawing faster |
| The kernel image | Variables: read, write. Code and constants: read. |
| [Modules](boot.md#modules) | Read |
| Everything else, such as ACPI tables and reserved memory | Not mapped |

These rules hold for every page:

- **No page is both writable and executable** (W^X). A bug that writes to the wrong address cannot change code, and data cannot run as code. The function that makes page table entries has no way to ask for both.
- **No second address gives more rights.** Code and constants are read-only in the direct map too.
- **Constants stay constant.** Some constants hold addresses, which the bootloader has to fill in when it loads the kernel. Limine leaves their pages writable. The linker marks them (*RELRO*), and Ferux maps them read-only.
- **Modules stay as they are.** Ferux takes their addresses from Limine's list of modules, not from the memory map, whose entries for them are only a hint. The whole last page of a module is mapped. The protocol gives each module its pages to itself.
- **The guard page below each stack is not mapped at all.** It is left out at both addresses. So is every other guard page in the kernel image that was unmapped before the switch.

The direct map uses 2 MiB pages where they fit, which needs fewer tables and fewer entries in the TLB, the CPU's cache of translations. A large page never covers two regions of the memory map, and never physical address 0, because the CPU can have different caching rules for the first MiB. The kernel image uses 4 KiB pages.

### Building the page tables

The kernel calls `ferux_core::paging::init()` once, after the IDT is loaded and the frame allocator is set up, and before anything maps device registers. Some mistakes in the page tables cannot be reported after the switch: if the CPU cannot reach the exception handlers, the machine resets without a message. So everything is checked before the switch. If a check fails, `init` returns an error that says what is wrong, and Limine's page tables stay active.

1. **The CPU.** No-execute protection and write protection in the kernel must be on, 5-level paging, global pages and process-context identifiers off, and the page attribute table (PAT) must have the caching types that Ferux uses. The Limine protocol guarantees this on every CPU that has no-execute protection and a PAT.
2. **The kernel image.** The ELF program headers at the start of the image say which pages have code, constants and variables. Limine reports the physical address. Every page in the headers must be mapped now, except the guard pages that Ferux unmapped.
3. **Building.** The tables are built in a block of frames that the CPU does not use yet. If the block is too small, `init` tries again with one twice as large, and at the end gives back the frames that it does not need. Mapping a page twice is an error. This part has no `unsafe` code.
4. **The check against the plan.** The finished tables are read again, the way the CPU reads them. Every page that was asked for must be there, with the right address, access and caching type. No page may be both writable and executable, and there must be no other page. The table for kernel memory must be there and empty.
5. **The check without the plan.** The plan can be wrong too, for example if a segment ends one page early. So the new tables are also compared with the active ones. Every page of the kernel image must lead to the same memory with the same access as before, except for the changes above. In the direct map, the same memory must not give more rights. The code that makes the switch, the kernel stack, the GDT, the TSS, the IDT, the exception stacks, all memory of the frame allocator and of the bootloader, the framebuffer and the modules must be mapped as their use needs it.

Then `init` writes the address of the new top-level table to CR3. Every address in use leads to the same memory as before, so the code runs on. The write also drops all old translations from the TLB. The frames of the page tables are never given back.

`paging::lookup(address)` returns the page that an address is in, as the active tables say, and `paging::for_each_page` goes through all of them. The test kernels use both.

After the switch, the page tables change in three places: [kernel memory](#kernel-memory) is mapped and unmapped, a page of [device registers](#device-registers) is mapped, and a [guard page](#guard-pages) is unmapped. No entry of the top-level table changes any more. The function that writes page table entries checks this, and panics otherwise, because the [address spaces of programs](#the-shared-upper-half) have copies of these entries.

## Kernel memory

A frame is one page of physical memory, and frames in a row are hard to find once memory has been in use for a while. Kernel memory solves this: its pages are in a row for the kernel, while their frames can be anywhere.

`ferux_core::paging::pages::allocate(count, guards)` returns `count` pages as a `Pages` value, or an error. A `count` of 0 is a mistake in the caller, so it panics.

| Error | Meaning |
|---|---|
| `OutOfFrames` | There are not enough free frames for the pages and their page tables. |
| `OutOfAddresses` | There are not enough free addresses in a row. Before `paging::init`, there are none. |

If a request fails halfway, everything that it did is undone. Only page tables that it added stay, and later requests use them.

A `Pages` value has these rules:

- **It has one owner.** Dropping the value gives the memory back. `bytes()` and `bytes_mut()` borrow the value, so safe code cannot use the memory after that.
- **It starts as zeros**, because the frame allocator fills every frame with zeros.
- **It is writable and never executable.**
- **It can have guard pages.** With `Guards::Around`, the addresses of one page before and one page after are reserved and never mapped. So an access just past either end causes a page fault. Guard pages use no memory. With `Guards::None`, other pages may come right before and after.
- **It can be given up and taken back.** `into_raw` returns a pointer and leaves the pages mapped. `Pages::from_raw` makes an owner again. It is `unsafe`, because the caller has to pass the same address, count and guards, and only once.

The functions need no heap, because the [kernel heap](heap.md#large-requests) is built on top of them. They work with interrupts on and off. Handlers of exceptions and of non-maskable interrupts must not call them or drop a `Pages` value, because the code that they stopped could hold one of the locks. Other interrupts are off while a lock is held.

### The range

Kernel memory has a range of 1 GiB at `0xffffff0000000000`. A bitmap has one bit for each page, 32 KiB in all, and uses the same code as [the frame allocator](#the-bitmap). A request takes the first free addresses that fit.

The range has entry 510 of the top-level table to itself. `paging::init` adds the level 3 table for it, which is empty at first. So no entry of the top-level table has to change later, and the range is in [every address space](#the-shared-upper-half). Tables at level 2 and 1 are added when a request needs them, and stay for the rest of the run. For the whole range, they take at most 513 frames, about 2 MiB.

### Giving memory back

The CPU keeps translations in the TLB, also when the page table entry has changed. If a frame got a new owner while the TLB still has its old address, two owners would share it. So the order matters when pages are given back:

1. Clear the page table entries.
2. Flush each page from the TLB with `invlpg`.
3. Give the frames back to the frame allocator.
4. Make the addresses free.

Steps 1 to 3 are done for up to 64 pages at a time. The lock of the page tables is held for steps 1 and 2, and interrupts are off during that time.

`invlpg` also drops what the CPU has cached from the upper levels. New pages need no flush, because the CPU never caches an entry that is not present.

Three locks are involved. The frame allocator may be called while the page tables are locked, but not the other way around. The lock of the addresses is never held together with another one.

### Not supported yet

- Pages cannot grow or shrink.
- With more than one CPU core, the other cores have to flush their TLBs too before a frame is given back.

## Memory of programs

The Ferux kernel does not start programs yet, so only the test kernels use this part. The code is in `ferux-core/src/paging/user_space.rs` and `user.rs`.

Each program has an address space of its own, a `UserSpace`. It has page tables for the lower half, which belong to the program, and [shares the upper half with the kernel](#the-shared-upper-half). `UserSpace::new()` makes one without memory for the program. The type owns the tables for the lower half and all memory in them. The addresses are divided like this:

| Virtual addresses | Who may use them |
|---|---|
| `0x0` to `0xffff` | Nobody. They are never mapped, so a null pointer causes a page fault, also with a small offset. |
| `0x10000` to `0x7fffffffefff` | The program |
| `0x7ffffffff000` to `0x7fffffffffff` | Nobody. This is the last page of the lower half, and it is never mapped. Some CPUs have errors that code at its very end can cause. |
| From `0xffff800000000000` | The kernel, the same in every address space |

`map(address, count, access)` maps `count` pages to new frames filled with zeros. `unmap(address, count)` gives pages back. The addresses will come from program files and from programs, so a wrong one is an error and never a panic:

| Error | Meaning |
|---|---|
| `NoPages` | `count` is 0. |
| `NotAligned` | The address is not at the start of a page. |
| `OutsideRange` | Some of the pages are not in the range for programs. |
| `AlreadyMapped` | One of the pages to map is mapped already. |
| `NotMapped` | One of the pages to unmap is not mapped. |
| `OutOfFrames` | There are not enough free frames for the pages and their page tables. |

These rules hold:

- **An error changes nothing.** If the memory runs out halfway, the pages and the page tables that were added for the request are freed again.
- **No page is both writable and executable.** A page is read-only, writable or executable, as for the kernel.
- **Every page is open to user mode, and no page of the kernel is.** The CPU lets a program use a page only if the entries at all four levels have the *user* bit. The functions that make entries for the kernel cannot set it. Two other functions make the entries for programs.
- **A page table is freed with its last page.** This is different from [kernel memory](#the-range), where page tables stay.
- **There is one owner.** Dropping a `UserSpace` gives every page of the program and every page table for them back to the frame allocator. The page tables themselves are the only list of these frames.
- **A change needs exclusive access.** The compiler refuses to change the tables while something else uses them. Code that lets the CPU use the tables borrows the `UserSpace` until it is done with them, also while its thread is paused. So the CPU cannot have old translations of a page that is freed, and nothing has to be flushed.

### The shared upper half

When a program causes an interrupt, the CPU stays on the page tables of the program. The handler, its stack and everything that it uses must be mapped there too. So the kernel is in every address space, at the same addresses, and closed to user mode.

A new top-level table gets copies of entries 256 to 511 of the kernel's top-level table. They lead to the same level 3 tables, not to copies of them:

| Entries | Kernel's top-level table | Top-level table of a program |
|---|---|---|
| 0 to 255 | Empty | Lead to the tables of the program |
| 256 to 511 | Lead to the tables of the kernel | Lead to the same tables of the kernel |

So when the kernel maps or unmaps memory for itself, the change is there in all address spaces at once. This works only if the top-level entries themselves never change after boot. `paging::init` makes all of them, and every later write to a page table checks that it is not in that table.

The kernel's tables do not belong to a `UserSpace`. Dropping one frees its top-level table, but nothing that entries 256 to 511 lead to.

### Switching to an address space

Writing the address of a top-level table to CR3 makes the CPU use it. The code goes on at the same addresses, because the kernel is in both. The same instruction drops all translations that the CPU has cached, also those from the upper levels, because Ferux uses no global pages and no process-context identifiers. `paging::init` checks that both are off.

`user_mode::run` does this at the start and at the end of each [run of a program](user-mode.md#the-way-into-user-mode-and-back). If the timer pauses the thread in between, the thread switch loads the kernel's own tables, and [loads those of the program again](user-mode.md#interrupts-while-a-program-runs) when the thread continues. So other threads never use them.

An address space must not be dropped while the CPU uses it. The compiler refuses that, because the CPU uses it only while it is borrowed. As one more check, dropping a `UserSpace` reads CR3, and panics if its table is there. Then nothing is freed, and the panic report works as always, because the kernel is in those tables too.

`UserSpace::activate(f)` runs a function while the CPU uses the address space, with interrupts off, and then loads the page tables from before. It is behind the Cargo feature `user-space-tests`, which only the test kernels enable, like the function that looks at every page and `fill`, which writes the code of a program into its executable pages.

### Copying data

A system call often names data in the memory of the program, for example a text to print. Every address and every length that comes from a program can be wrong, by mistake or on purpose. So the kernel reaches the memory of a program only through these functions of `UserSpace`:

| Function | What it does |
|---|---|
| `read(address, buffer)` | Fills a buffer of the kernel with bytes of the program |
| `write(address, data)` | Writes bytes of the kernel to the memory of the program |
| `read_u32(address)`, `read_u64(address)` | Read a number, with the lowest byte first. It can be at any address. |

They look up each page in the page tables of the program, check it, and copy through the direct map. The CPU does not have to use the address space. A wrong address is an error:

| Error | Meaning |
|---|---|
| `OutsideRange` | Some of the bytes are not in the range for programs, or the address plus the length wraps around. This is checked first, so nothing was copied. |
| `NotMapped` | A page is not mapped. |
| `ClosedToUser` | A page is mapped, but the entry at one of the four levels does not allow user mode. |
| `NotWritable` | Only for `write`: the program must not write to the page. This is true for read-only and for executable pages. |

These are the rules for data from programs:

- **An address of a program is a number.** The kernel never makes a pointer or a reference from it. So a page fault in the kernel is always a mistake in the kernel, and never caused by a wrong address from a program. On CPUs with [SMAP](cpu.md#protections-between-the-kernel-and-programs), the kernel cannot use such an address directly at all.
- **Copy once, then check the copy.** The program can change its memory after the check. Code that checks the memory of the program and then copies it again can get other data than it has checked.
- **Build values from bytes.** Bytes from a program can have any value, but some types of Rust, such as `bool`, cannot. So the kernel copies bytes and makes numbers from them.
- **Limit a length before memory is allocated for it.** Otherwise a program could make the kernel use up all memory.
- **A write can fail after a part of the data was written.** The pages are checked and written one after the other. If a page is wrong, the data for all pages before it is written, and nothing from there on. After a read that failed, the buffer may hold a part of the data, and must not be used.
- **Copying nothing always works.** With a length of 0, the address does not matter: an empty slice in Rust has an address that nothing is mapped at.

Reading borrows the `UserSpace`, and writing borrows it exclusively. [Running a program](user-mode.md#running-a-program) needs exclusive access too. So a program cannot change its memory during a copy.

### Protection against Meltdown

There is none. Some CPUs, mainly older ones from Intel, have an error that lets a program find out what is in kernel memory by measuring times. The user bit does not stop that, because the kernel is mapped while the program runs. The direct map has all memory that Ferux uses, so a program could read the memory of other programs too. Protection would need separate page tables for the kernel, which make every entry to the kernel slower.

The kernel logs a warning at boot if the CPU may have this error:

```text
[WARN ] This CPU may be open to the Meltdown attack. Ferux has no protection against it
```

There is no warning for CPUs of AMD, which do not have the error, and for CPUs that report that they do not have it (the bit RDCL_NO). Some older CPUs do not have the error but cannot report it, so the warning can be wrong for them.

### Not supported yet

- No [system call](system-calls.md) uses the memory of a program yet.
- Program files cannot be loaded.
- Programs cannot share memory.
- All memory is taken when it is mapped, not when it is used first. There is no copy on write.
- There are no large pages for programs.
- With more than one CPU core, a `UserSpace` must not be in use on any of them when it is dropped.
- A program with several threads could change its memory while the kernel copies it. The copy is not made for that.

## Device registers

Devices such as the local APIC, the interrupt controller of each CPU core, have *registers* at fixed physical addresses. Reading or writing them talks to the device, not to memory. The direct map does not cover them, so they need a mapping of their own.

`ferux_core::paging::map_device_page(physical)` maps one 4 KiB page of device registers and returns a `DevicePage`:

- The page is in [the range for kernel memory](#the-range), with a guard page on each side. So code that runs past the end of other memory causes a page fault and does not reach the registers.
- The page is writable, not executable, and *uncached*: every read and write goes straight to the device. The entry sets the cache-disable and write-through bits, which select entry 3 of the PAT. Limine sets PAT entry 3 to uncached, and Ferux checks it before it maps anything.
- The mapping stays for the rest of the run.

`DevicePage::read_u32(offset)` reads a 32-bit register. It is safe. `DevicePage::write_u32(offset, value)` is `unsafe`, because a write can make a device change memory, for example by starting a transfer into it. So drivers that write device registers belong in `ferux-core`, behind safe functions. The timer setup maps the local APIC this way (see [Interrupts and timer](interrupts.md#the-local-apic)).

`map_device_page` refuses, and maps nothing, if:

- `paging::init` has not switched to Ferux's own page tables yet. Limine's direct map may have the registers as normal memory;
- the address is not at the start of a page, or beyond what the CPU can address;
- the memory map lists the page as anything but *reserved*. Any other kind may be memory that Rust code uses, or memory that the direct map already maps with a different caching type. The CPU does not refuse that, but its behavior is then undefined. Pages that the memory map does not list, such as the local APIC on QEMU, are allowed;
- the page is in the kernel image, in the framebuffer or in a module. The memory map may leave these out. So Ferux looks up the physical addresses of the first two in its own page tables, and has a list of the pages of the modules;
- no-execute protection is off, or PAT entry 3 does not mean uncached;
- there is no memory map;
- there are not enough free frames for page tables, or not enough free addresses.

## Guard pages

A *guard page* is a page that is never used, so that any access to it is a bug. If it is not mapped, such an access causes a page fault instead of silently changing other data. A typical place for one is right below a stack, so that a stack overflow faults. The kernel stack and the three stacks for exceptions each have one (see [CPU setup](cpu.md#the-kernel-stack)), and so do the [stacks of threads](threads.md#stacks).

A `GuardPage` is declared as a `static`. It is page-aligned and exactly one page large, so nothing else shares its page, and its contents are private, so no code reads or writes them. It is a variable, not a constant, because its bytes are in an `UnsafeCell`. The compiler may give two constants with the same bytes the same address, but never a constant and a variable. A `'static` reference to a constant `GuardPage` does not compile, and the function takes only such a reference. That is why `ferux_core::paging::unmap_guard_page(&GUARD)` can be safe. It marks the page as not present and removes it from the TLB with `invlpg`.

A guard page can be unmapped before or after the switch to Ferux's own page tables. Before the switch, the new tables leave it out. After it, only the address in the kernel image is unmapped, and the direct map still has the page. The kernel unmaps the guard pages below its stacks before the switch. The new tables leave these out in any case, also if they were still mapped.

`unmap_guard_page` refuses, and writes nothing, if the page is not in the kernel image, is already unmapped, or is mapped as part of a larger page, or if 5-level paging is on or Limine gave no direct map.

## How the edits are checked

`unmap_guard_page` walks the tables from the top-level table down. Every entry on the way must be present and must not map a large page, and the entry of the guard page must be present. Only then is it written.

In the range for kernel memory, the entry of a page must be empty before the page is mapped, and present before it is unmapped. Anything else means that the bookkeeping is wrong, so it is a panic.

The top-level table of the kernel must not change after boot. The function that writes an entry compares the address of the table with it, whoever calls it, so such a write is a panic too.

One lock makes sure that only one edit of the kernel's tables runs at a time, and none during the switch. The tables of a program need no lock, because a change needs exclusive access to its `UserSpace`.

## Testing

The unit tests of the frame allocator use ordinary memory in place of physical memory. They cover memory maps that QEMU does not have: gaps, regions that are not aligned, very small regions, overlaps, no usable memory, and memory of the bootloader next to usable memory or far above it. One test compares the bitmap with a simple list over 20,000 requests, and another allocates and frees from four threads. They also run [under Miri](testing.md#unit-tests-under-miri).

For the page tables, the unit tests build and read tables in ordinary memory. They use the memory map of QEMU, one with 1 TiB, and random ones that are compared with a simple list. They check the entry encoding, the CPU checks, the ELF program headers, where large pages fit, that modules are read-only, and that every refused edit writes nothing. The two checks before the switch have tests of their own: each one gets tables with one mistake at a time, and must find it. Doc tests check that a `static` guard page compiles and that a `'static` reference to a constant one does not.

The unit tests of kernel memory use the real frame allocator, page tables in ordinary memory, and a list in place of the TLB. They check the order of the steps above, let requests fail at every possible point and compare the state before and after, and allocate and free from four threads.

The unit tests of the memory of programs use the real frame allocator and page tables in ordinary memory too. They check the limits of the range, numbers of pages that overflow, and requests with a page that is mapped already or is missing. They let requests fail at every frame that they need and compare the state before and after. One test compares the tables and the number of free frames with a simple list after each of 5,000 steps. Another one checks that the upper half is shared with the kernel, that it is closed to user mode, and that dropping an address space leaves the kernel's tables as they were. The tests of copying cover a page that is missing in the middle, pages that are not writable, an entry at each level that forbids the access, addresses of the kernel, the first and the last byte of the range, a length of zero, and lengths that wrap around.

| Test kernel | Checks |
|---|---|
| `frames` | Every frame is allocated and written to, keeps its own contents, and is freed, twice. Each one is usable memory filled with zeros, and the counts match the memory map. 512 frames in a row are aligned to 2 MiB. Allocating before `init`, a second `init` and a request that is too large are refused. |
| `reclaim_memory` | The bootloader's memory is refused on its GDT and on its page tables, then added once. The number of free frames grows by exactly the frames in the memory map. Every frame is then allocated and overwritten. After that, the boot information and the page tables are unchanged, the timer ticks, the screen scrolls, a breakpoint continues, a panic prints its report, and nothing else has written to the frames. |
| `device_page` | A device page before the switch, an address that is not page-aligned, one that is too high for the CPU and a usable memory page are refused. The local APIC page is mapped in the range for kernel memory, uncached and not executable, with a guard page on each side. A second mapping has another address, and both read the same version register of an integrated local APIC. |
| `guard_page` | The guard pages are not among the constants. One is unmapped once, a second unmap is refused, and Ferux's own page tables leave the page out. Another one is read, unmapped after the switch, and read again. The second read gives a page fault report with the page's address in CR2. |
| `address_space` | On Ferux's own page tables, no page is writable and executable, for programs, or in the lower half. Code, constants and variables have the right access at both of their addresses. All usable and reclaimable memory is mapped, the framebuffer is write-combining, only the local APIC is uncached, it is the only page in the range for kernel memory, and the direct map has no other memory. Every other page belongs to the kernel image. The guard page below each stack is not mapped at either address. `init` is refused before the IDT is loaded, and when it is called a second time. |
| `pages` | Kernel memory has the right access and holds zeros, while its frames are not in a row. Guard pages are not mapped. After 500 rounds of allocating and freeing, no frame is lost. An address that is used again leads to its new frame. A request for all free memory fails and is undone, and requests that are larger than the range are refused. |
| `user_space` | Two address spaces have different data at the same address, and the CPU reads the right data in each. Meanwhile, interrupts are off, and a breakpoint is handled. Kernel memory that is mapped later is in both, also if it is mapped while the CPU uses one of them. All pages in the lower half are open to user mode, all pages of the kernel are there and closed to it, and no page is both writable and executable. After 1,000 address spaces, as many frames are free as after the first one. |
| `user_copy` | Data is written to an address space that the CPU does not use, across a page border, and read back. The CPU reads the same data at the addresses of the program. Addresses of the kernel, a length that wraps around, a read-only page and a page that is missing are errors, and the memory there does not change. |
| `user_space_in_use` | Dropping an address space that the CPU uses gives a panic report, which is printed while the CPU still uses it. |
| `page_after_free` | A read of kernel memory that was given back gives a page fault report with error code `0x0`, a read of a page that is not mapped. |
| `modules` | Four modules have the right names and sizes: an empty one, one of 27 bytes, one of three pages and 5 bytes, and one of 4 MiB and 1 byte. Every byte is right on Limine's page tables, on Ferux's own, and after every free frame was overwritten, with those that the bootloader used. Every page of a module is read-only, not executable and closed to programs. |
| `write_module` | A write to a module gives a page fault report with error code `0x3`. |
| `write_code`, `write_constant`, `write_constant_direct_map` | A write to code, to a constant, and to a constant through the direct map gives a page fault report with error code `0x3`, a write to a page that is mapped. |
| `run_data`, `run_direct_map` | A jump to a variable and to a frame in the direct map gives a page fault report with error code `0x11`, an instruction fetch from a page that is mapped. |
