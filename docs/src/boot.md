# Boot and serial output

This chapter describes how Ferux starts and how it writes its first output.

## Boot sequence

1. The UEFI firmware starts Limine from `EFI/BOOT/BOOTX64.EFI` on the boot drive. In QEMU, the firmware is OVMF.
2. Limine reads `EFI/BOOT/limine.conf` and loads the kernel file `boot/ferux` with the Limine boot protocol. These are the paths in the boot directory that `cargo xtask build` creates. In the [release image](releases.md#the-release-image), the configuration is `boot/limine/limine.conf`. From a CD or a USB drive that the image was written to, the firmware starts Limine from the FAT image `boot/limine/limine-uefi-cd.bin`.
3. Limine maps the kernel at `0xffffffff80000000` or above. The kernel is a position-independent executable, so Limine moves it there by itself.
4. Limine finds the kernel's *requests* and fills in its *responses*, described below.
5. Limine jumps to the kernel's entry point, `_start`. At this point, the CPU is in 64-bit mode with paging enabled, interrupts are disabled, the stack is at least 64 KiB, and the UEFI boot services have exited.
6. `_start` checks the base revision, copies what Limine reported into the kernel image, switches to the [kernel stack](cpu.md#the-kernel-stack), then calls the kernel's main function.
7. The kernel sets up the serial port and the [screen](console.md), loads its own GDT, TSS and IDT, unmaps the guard page below each stack (see [CPU setup](cpu.md)), and logs what the bootloader reported.
8. The kernel sets up the [frame allocator](memory.md#the-frame-allocator). If that fails, the boot stops with a panic report.
9. The kernel builds its own [page tables](memory.md#page-tables), checks them, and switches to them. If a check fails, the boot stops with a panic report, still on Limine's page tables.
10. The kernel gives the memory that Limine used to the frame allocator (see [Reusing the bootloader's memory](memory.md#reusing-the-bootloaders-memory)). If that fails, it logs a warning and continues without this memory.
11. The kernel starts the [timer](interrupts.md), turns interrupts on, starts [threads](threads.md), and sets up the [keyboard](keyboard.md). The boot goes on in the main thread. A thread of its own logs each key press. At the end of the boot, the main thread waits for good.

## Limine requests

The kernel asks Limine for information with requests. A request is a structure with a fixed ID that Limine finds in the loaded kernel image. Before it starts the kernel, Limine writes a pointer to its response into each request it understood. The requests are defined in `ferux-core/src/boot.rs`, following the [Limine protocol specification](https://github.com/limine-bootloader/limine-protocol/blob/trunk/PROTOCOL.md).

| Request | What Ferux gets |
|---|---|
| Base revision tag | Confirmation that Limine supports base revision 6 of the protocol, and loaded Ferux with it |
| Bootloader info | The bootloader's name and version |
| Memory map | The physical memory regions and their kinds, such as usable RAM, reserved memory and ACPI tables |
| Framebuffer | The screen's pixel memory and its format, described in [Framebuffer console](console.md) |
| Higher-half direct map | The virtual offset at which Limine maps physical memory, described in [Memory](memory.md#the-address-space) |
| Executable address | The physical and the virtual address of the kernel image |
| Paging mode | No information. The request makes Limine start Ferux with 4-level paging, the only mode that Ferux supports. |

Limine looks for the IDs in the whole kernel image and does not know which crate a request comes from. A `static` with the right numbers needs no `unsafe` code, but Limine writes a pointer into it, or even starts other CPU cores. Two things prevent this:

- The requests of `ferux-core` are in one `static`, between the start and the end marker of the protocol. Limine ignores requests outside the markers.
- Every `cargo xtask` command that builds the kernel also checks the kernel file. It fails if the file has another marker, or a request outside the markers. Limine stops at the first end marker, so a second set of markers in front of the right one would replace it. The check also fails if a relocation gives anything but an address in the kernel, because Limine relocates the kernel before it looks for the markers.

A plain `cargo build` does not check the kernel file.

If Limine does not support base revision 6, the responses may not have the layout that Ferux expects. The entry point then writes an error to the serial port and halts.

### Copies of the responses

The responses are in memory of the kind *bootloader reclaimable*, which an operating system may reuse once it no longer needs the data there. So the entry point copies what Ferux needs into the kernel image, before the kernel's main function runs:

- the memory map;
- the bootloader's name and version;
- the address and the format of the first framebuffer;
- the offset of the higher-half direct map;
- the physical and the virtual address of the kernel image.

After that, Ferux never reads the responses again. The compiler checks this: in `ferux-core`, a reference to a response can exist only as long as a value of the private type `BootloaderMemory`, and the frame allocator takes that value before it [reuses the memory](memory.md#reusing-the-bootloaders-memory). `ferux_core::boot` gives access only to the copies, so it works the same before and after.

The copies have fixed sizes, because there is no memory allocator at that time:

- There is room for 1024 memory map regions, which is also the most that Limine 12 passes on. If a map is longer, Ferux uses no part of it, logs an error and stops the boot, because a region that is left out could be memory that is in use.
- The name and the version are cut after 64 bytes.

The copy of the memory map does not change when Ferux reuses the memory. It still lists these regions as bootloader reclaimable.

## The entry point

Limine starts the kernel at the address of the ELF entry symbol `_start`. Defining it needs the `unsafe` attribute `#[unsafe(no_mangle)]`, which the `kernel` crate forbids. So `ferux-core` provides the macro `entry_point!`, and the kernel uses it:

```rust,ignore
ferux_core::entry_point!(kernel_main);

fn kernel_main() -> ! {
    // ...
}
```

The macro expands to the `_start` function inside the `kernel` crate. The compiler does not report `unsafe` code that a macro from another crate produces, so `#![forbid(unsafe_code)]` does not stop this. The `unsafe` code is written in `ferux-core` and reviewed as part of the trusted core. Every macro that `ferux-core` exports is reviewed the same way.

## Serial output

The serial port is the first output of Ferux. QEMU shows it on the terminal, and CI can read it.

`ferux-core` has a driver for the 16550 UART at COM1, I/O port `0x3F8`:

- It sets the port to 115200 baud, 8 data bits, no parity and 1 stop bit.
- It first waits until the UART has sent the last output of the firmware or the bootloader.
- It tests the UART in loopback mode: a byte it sends must come back. The byte needs about 87 microseconds, so the driver waits until the UART reports it. If the test fails, there is probably no serial port, and all output is dropped.
- Before each byte, it waits until the UART can take the next one.
- Each wait has a limit of one million reads of the status register, about one second on a PC. In a virtual machine, it can be several times longer or shorter. The limit does not use the timer, because the serial port starts first. If the UART does not get ready for a byte in this time, the driver drops output until the UART is ready again, so text can be missing. A panic report gets one full wait of its own, even if earlier text was dropped. A broken serial port can delay the boot or a panic report, but it cannot stop them.
- It sends a line feed as carriage return and line feed, which serial terminals expect.
- All access to the UART goes through one spin lock, so lines from different callers do not mix. Only a [panic report](panics.md) uses it without taking the lock.

I/O port access is `unsafe`, because a write to a port can change how a device behaves. The driver owns the COM1 ports, uses them only while it holds the lock or during a panic report, and offers only safe functions.

## The log

The kernel writes its log to the serial port and to the [screen](console.md). Each message is one line with its level in front. The levels are, from most to least important:

| Level | Macro | Meaning |
|---|---|---|
| `ERROR` | `error!` | Something failed. |
| `WARN` | `warning!` | Something unexpected happened, but the kernel continues. |
| `INFO` | `info!` | Normal progress. |
| `DEBUG` | `debug!` | Details for finding problems. |

All levels are written for now. A boot in QEMU looks like this, with the memory map shortened:

```text
[INFO ] Ferux 0.3.0 booting
[INFO ] Limine base revision 6
[INFO ] GDT and TSS loaded
[INFO ] IDT loaded
[INFO ] Stack guard pages unmapped
[INFO ] Screen: 1280x800 pixels, 32 bits per pixel, 160x50 text console
[INFO ] Bootloader: Limine 12.11.3
[DEBUG] Memory 0x0000000000000000 - 0x0000000000001000 BootloaderReclaimable
[DEBUG] Memory 0x0000000000001000 - 0x00000000000a0000 Usable
...
[INFO ] Memory map: 34 regions, 201 MiB usable
[INFO ] Frame allocator: 200 MiB free (51331 frames of 4 KiB)
[INFO ] Page tables: Ferux's own, 21 tables
[INFO ] Bootloader memory: 48 MiB reused (12325 frames)
[INFO ] Timer: PIT at 99.998 Hz (100 Hz requested)
[INFO ] Interrupts enabled
[INFO ] Threads: started, the boot goes on in thread 0 "main"
[INFO ] Keyboard: PS/2, US layout
[INFO ] Nothing more to do yet. Waiting for interrupts.
```
