//! The Ferux kernel.
//!
//! Limine loads the kernel and starts it at the entry point that
//! [`ferux_core::entry_point!`] defines, which switches to the kernel stack.
//! The kernel then sets up the serial port and the screen, loads its own GDT,
//! TSS and IDT, unmaps the guard page below each stack, logs what the
//! bootloader reports, sets up the frame allocator, switches to its own page
//! tables, reuses the bootloader's memory, starts the timer, turns interrupts
//! on, starts threads, and sets up the keyboard. A thread of its own logs each key
//! press.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;

use ferux_core::boot::{self, MemoryKind};
use ferux_core::cpu::{self, gdt, idt, protection};
use ferux_core::keyboard::{self, Input};
use ferux_core::{frames, paging, stack, thread, timer};
use kernel::keyboard::{Action, Decoder};
use kernel::{debug, error, info, log, warning};

ferux_core::entry_point!(kernel_main);

fn kernel_main() -> ! {
    let outputs = log::init();
    info!("Ferux {} booting", env!("CARGO_PKG_VERSION"));
    info!("Limine base revision {}", boot::base_revision());

    gdt::init().expect("the GDT is loaded only once, here");
    info!("GDT and TSS loaded");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here, after the GDT");
    info!("IDT loaded");
    stack::protect().expect("the stack guard pages are unmapped only once, here");
    info!("Stack guard pages unmapped");

    match outputs.screen {
        Some((format, columns, rows)) => info!(
            "Screen: {}x{} pixels, {} bits per pixel, {columns}x{rows} text console",
            format.width(),
            format.height(),
            format.bytes_per_pixel() * 8
        ),
        None => warning!("No framebuffer that Ferux can draw on, so the log goes to serial only"),
    }
    if !outputs.serial {
        warning!("No serial port, so the log goes to the screen only");
    }

    match boot::bootloader_info() {
        Some(bootloader) => info!("Bootloader: {} {}", bootloader.name, bootloader.version),
        None => warning!("The bootloader did not report its name and version"),
    }

    match boot::memory_map() {
        Ok(regions) => {
            let mut count = 0;
            let mut usable = 0;
            for region in regions {
                debug!(
                    "Memory {:#018x} - {:#018x} {:?}",
                    region.base,
                    region.base.saturating_add(region.length),
                    region.kind
                );
                count += 1;
                if region.kind == MemoryKind::Usable {
                    usable += region.length;
                }
            }
            info!(
                "Memory map: {count} regions, {} MiB usable",
                usable / (1024 * 1024)
            );
        }
        Err(error) => error!("No memory map: {error:?}"),
    }
    match boot::modules() {
        Ok(modules) => {
            for module in modules {
                info!("Module: {}, {} bytes", module.name, module.contents.len());
            }
        }
        // The kernel can run without its modules.
        Err(error) => warning!("No module is used: {error:?}"),
    }

    // Nothing more can start without memory, so a failure stops the boot.
    frames::init().expect("could not set up the frame allocator");
    let counts = frames::counts();
    info!(
        "Frame allocator: {} MiB free ({} frames of {} KiB)",
        counts.free * frames::FRAME_SIZE / (1024 * 1024),
        counts.free,
        frames::FRAME_SIZE / 1024
    );
    // The timer maps a device page, so this must come first.
    let page_tables = paging::init().expect("could not switch to Ferux's own page tables");
    info!("Page tables: Ferux's own, {} tables", page_tables.tables);
    info!("CPU protections: {}", protection::active());
    if protection::meltdown_possible() {
        warning!("This CPU may be open to the Meltdown attack. Ferux has no protection against it");
    }
    // Nothing uses the bootloader's GDT, stack or page tables any more. The
    // kernel can run without this memory, so a failure does not stop the boot.
    match frames::reclaim_bootloader_memory() {
        Ok(count) => info!(
            "Bootloader memory: {} MiB reused ({count} frames)",
            count * frames::FRAME_SIZE / (1024 * 1024)
        ),
        Err(error) => warning!("The bootloader's memory is not reused: {error:?}"),
    }

    // Without a way for interrupts to reach the CPU core, a failure stops the
    // boot.
    timer::init(None).expect("could not start the timer");
    let millihertz = timer::frequency_millihertz();
    info!(
        "Timer: PIT at {}.{:03} Hz ({} Hz requested)",
        millihertz / 1000,
        millihertz % 1000,
        timer::REQUESTED_HZ
    );
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");
    info!("Interrupts enabled");

    // This code becomes the main thread.
    thread::init().expect("could not start threads");
    if let Some(main) = thread::current() {
        info!("Threads: started, the boot goes on in thread {main}");
    }

    match keyboard::init() {
        Ok(()) => match thread::spawn("keyboard", log_keys) {
            Ok(_) => info!("Keyboard: PS/2, US layout"),
            Err(error) => warning!("No thread for the keyboard: {error:?}"),
        },
        Err(keyboard::Error::NoTicks) => {
            warning!("The timer gives no interrupts, so the keyboard is not started");
        }
        Err(error) => warning!("No PS/2 keyboard: {error:?}"),
    }

    info!("Nothing more to do yet. Waiting for interrupts.");
    thread::wait_forever()
}

/// Logs one line for each key press, for good. The thread waits between key
/// presses.
fn log_keys() {
    let mut decoder = Decoder::new();
    loop {
        match keyboard::read() {
            Input::Byte(byte) => {
                if let Some(event) = decoder.decode(byte)
                    && event.action == Action::Pressed
                {
                    info!("Key: {event}");
                }
            }
            Input::Dropped(count) => {
                warning!("{count} bytes from the keyboard were dropped");
                decoder.release_all();
            }
        }
    }
}

/// Reports a panic on the serial port and the screen, then stops the CPU
/// core.
#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
