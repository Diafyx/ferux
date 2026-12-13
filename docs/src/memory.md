# Memory mappings

Ferux runs on the page tables that Limine built. Full memory management, with its own page tables and a memory allocator, comes later. Until then, Ferux can make two small, checked edits to Limine's tables: map one page of device registers, and unmap a guard page. The code is in `ferux-core/src/paging.rs`.

## Page tables

The CPU translates every virtual address to a physical address through *page tables*. Ferux uses 4-level paging. Each table is 4 KiB and holds 512 entries:

| Level | Table | One entry covers |
|---|---|---|
| 4 | The top-level table. CR3 holds its physical address. | 512 GiB |
| 3 | | 1 GiB |
| 2 | | 2 MiB |
| 1 | The page table | One 4 KiB page |

An entry at level 3 or 2 either points to the next table or maps a *large page* of 1 GiB or 2 MiB itself. An entry has a *present* bit: if it is clear, the CPU raises a page fault on any access through it. Other bits control writing, running code and caching.

Limine maps the kernel image at `0xffffffff80000000` with 4 KiB pages. It also maps physical memory at a fixed offset, the *higher-half direct map* (HHDM): physical address `p` is at virtual address `HHDM offset + p`. The page tables themselves are in bootloader-reclaimable memory, which the HHDM covers, so Ferux reads and writes them there.

Ferux asks Limine for 4-level paging with the paging mode request, even on a CPU that supports 5-level paging. Each edit still checks CR4 and refuses if 5-level paging is on.

## Device registers

Devices such as the local APIC, the interrupt controller of each CPU core, have *registers* at fixed physical addresses. Reading or writing them talks to the device, not to memory. Limine's direct map does not cover them, so Ferux has to map them itself.

`ferux_core::paging::map_device_page(physical)` maps one 4 KiB page of device registers and returns a `DevicePage`:

- The page goes in the 2 MiB slot right after the kernel image. The first call installs a page table for this slot. That page table is reserved inside the kernel image, so no memory allocator is needed. The slot has room for 512 device pages, mapped one after the other.
- The page is writable, not executable, and *uncached*: every read and write goes straight to the device. The entry sets the cache-disable and write-through bits, which select entry 3 of the CPU's page attribute table (PAT). Limine sets PAT entry 3 to uncached, and Ferux checks it before it maps anything.
- The mapping stays for the rest of the run.

`DevicePage::read_u32(offset)` reads a 32-bit register. It is safe. `DevicePage::write_u32(offset, value)` is `unsafe`, because a write can make a device change memory, for example by starting a transfer into it. So drivers that write device registers belong in `ferux-core`, behind safe functions. The timer setup maps the local APIC this way (see [Interrupts and timer](interrupts.md#the-local-apic)).

`map_device_page` refuses, and writes nothing, if:

- the address is not at the start of a page, or beyond what the CPU can address;
- the memory map lists the page as anything but *reserved*. Any other kind may be memory that Rust code uses, or memory that the direct map already maps with a different caching type, which the CPU does not allow. Pages that the memory map does not list, such as the local APIC on QEMU, are allowed;
- PAT entry 3 does not mean uncached;
- 5-level paging is on, or Limine gave no direct map or no memory map;
- the slot after the kernel image is already in use, or full.

## Guard pages

A *guard page* is a page that is never used, so that any access to it is a bug. If it is not mapped, such an access causes a page fault instead of silently changing other data. A typical place for one is right below a stack, so that a stack overflow faults. The kernel stack has one (see [CPU setup](cpu.md#the-kernel-stack)).

A `GuardPage` is declared as a `static`. It is page-aligned and exactly one page large, so nothing else shares its page, and its contents are private, so no code reads or writes them. That is why `ferux_core::paging::unmap_guard_page(&GUARD)` can be safe. It marks the page as not present and removes it from the TLB, the CPU's cache of translations, with `invlpg`.

`unmap_guard_page` refuses, and writes nothing, if the page is not in the kernel image, is already unmapped, or is mapped as part of a larger page, or if 5-level paging is on or Limine gave no direct map.

## How the edits are checked

Both edits walk the tables from the top-level table down. Every entry on the way must be present and must not map a large page. The entry that an edit changes is checked first: the level 2 entry for the device page slot must be empty, a device page entry must be empty, and a guard page entry must be present. Only then is the entry written. One lock makes sure that only one edit runs at a time.

## Testing

Unit tests run the walk on fake page tables in a map, so they also cover cases that QEMU cannot show, such as a large page on the way. They check the entry encoding, the PAT check, the memory map check, and that every refused edit writes nothing.

| Test kernel | Checks |
|---|---|
| `device_page` | An address that is not page-aligned and a usable memory page are refused. The local APIC page is mapped after the kernel image, the next one in the next slot, and the version register reads as an integrated local APIC. |
| `guard_page` | A guard page is unmapped once, and a second unmap is refused. A read of the page then gives a page fault report with the page's address in CR2. |
